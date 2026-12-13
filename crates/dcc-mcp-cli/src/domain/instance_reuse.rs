//! Pure instance-reuse decision rule shared with `dcc_mcp_core`.
//!
//! This is a faithful Rust port of `decide_instance_reuse` in the Python core.
//! It performs no I/O: callers observe instances and local host processes,
//! decide, then execute the returned action. Keeping it side-effect-free
//! makes the contract testable once and identical across the CLI launch path
//! and the Python adapters.
//!
//! Precedence:
//! 1. A pinned instance id must be honored or the operation is blocked.
//! 2. Launch requires a confirmed zero-instance state; unroutable rows and
//!    local host processes are pending registration and block instead.
//! 3. Unsaved work is protected before any replacement, including reload.
//! 4. Code reload is the only reason to restart a process; attaching keeps
//!    the scene untouched and wins over force-discard.
//! 5. One routable instance attaches or gets a new in-process scene.

use std::fmt;

pub const ATTACH: &str = "attach";
pub const NEW_SCENE: &str = "new_scene";
pub const SAVE_FIRST: &str = "save_first";
pub const RESTART: &str = "restart";
pub const LAUNCH: &str = "launch";
pub const BLOCKED: &str = "blocked";

pub const PINNED_UNAVAILABLE: &str = "pinned_instance_unavailable";
pub const AMBIGUOUS: &str = "ambiguous_instances";
pub const ZERO_INSTANCES: &str = "zero_instances";
pub const PENDING_REGISTRATION: &str = "pending_instance_registration";
pub const SCENE_CLEAN: &str = "scene_clean";
pub const SCENE_PRESERVED: &str = "scene_preserved";
pub const SCENE_DIRTY: &str = "scene_dirty";
pub const SCENE_DIRTY_FORCED: &str = "scene_dirty_force_discarded";
pub const CODE_RELOAD: &str = "code_reload_required";

/// One observation of a routable DCC instance.
#[derive(Clone, Debug)]
pub struct ObservedInstance {
    pub instance_id: String,
    pub dcc_type: String,
    pub pid: u32,
    pub routable: bool,
    pub scene_dirty: bool,
}

impl ObservedInstance {
    pub fn new(instance_id: impl Into<String>, dcc_type: impl Into<String>, pid: u32) -> Self {
        Self {
            instance_id: instance_id.into(),
            dcc_type: dcc_type.into(),
            pid,
            routable: true,
            scene_dirty: false,
        }
    }
}

/// A local host process without a live registration.
#[derive(Clone, Debug)]
pub struct ObservedProcess {
    pub dcc_type: String,
    pub pid: u32,
}

/// The action a caller should take for a task continuation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReuseDecision {
    pub action: String,
    pub instance_id: Option<String>,
    pub pid: u32,
    pub reason: String,
}

impl ReuseDecision {
    fn new(action: &str, reason: &str) -> Self {
        Self {
            action: action.to_owned(),
            instance_id: None,
            pid: 0,
            reason: reason.to_owned(),
        }
    }

    fn for_instance(instance: &ObservedInstance, action: &str, reason: &str) -> Self {
        Self {
            action: action.to_owned(),
            instance_id: Some(instance.instance_id.clone()),
            pid: instance.pid,
            reason: reason.to_owned(),
        }
    }
}

impl fmt::Display for ReuseDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.action, self.reason)
    }
}

/// Whether `id` is canonical UUID text, mirroring core's `normalize_instance_id`.
fn is_canonical_instance_id(id: &str) -> bool {
    let text = id.trim();
    if text.is_empty() {
        return false;
    }
    let grouped = text.replace('-', "");
    grouped.len() == 32 && grouped.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Default)]
pub struct DecideOptions {
    pub pinned_instance_id: Option<String>,
    pub replace_scene: bool,
    pub force_discard_dirty: bool,
    pub code_reload_required: bool,
    pub local_processes: Vec<ObservedProcess>,
}

impl DecideOptions {
    pub fn new() -> Self {
        Self {
            replace_scene: true,
            ..Self::default()
        }
    }
}

fn matching_instances<'a>(
    observations: &'a [ObservedInstance],
    dcc_type: &str,
    pinned: Option<&str>,
) -> Vec<&'a ObservedInstance> {
    let pin = pinned.map(str::trim).filter(|id| !id.is_empty());
    // A syntactically invalid pin can never be honored.
    if pinned.is_some() && pin.is_none_or(|id| !is_canonical_instance_id(id)) {
        return Vec::new();
    }
    observations
        .iter()
        .filter(|item| item.routable)
        .filter(|item| item.dcc_type.eq_ignore_ascii_case(dcc_type))
        .filter(|item| is_canonical_instance_id(&item.instance_id))
        .filter(|item| {
            pin.is_none_or(|expected| item.instance_id.trim().eq_ignore_ascii_case(expected))
        })
        .collect()
}

fn has_pending_process(
    observations: &[ObservedInstance],
    local_processes: &[ObservedProcess],
    dcc_type: &str,
) -> bool {
    local_processes
        .iter()
        .any(|process| process.dcc_type.eq_ignore_ascii_case(dcc_type) && process.pid > 0)
        || observations
            .iter()
            .any(|item| !item.routable && item.dcc_type.eq_ignore_ascii_case(dcc_type))
}

/// Decide how to continue a task without launching a needless new host.
pub fn decide_instance_reuse(
    observations: &[ObservedInstance],
    dcc_type: &str,
    options: &DecideOptions,
) -> ReuseDecision {
    let matches = matching_instances(
        observations,
        dcc_type,
        options.pinned_instance_id.as_deref(),
    );

    if options.pinned_instance_id.is_some() && matches.is_empty() {
        return ReuseDecision::new(BLOCKED, PINNED_UNAVAILABLE);
    }

    if matches.is_empty() {
        if has_pending_process(observations, &options.local_processes, dcc_type) {
            return ReuseDecision::new(BLOCKED, PENDING_REGISTRATION);
        }
        return ReuseDecision::new(LAUNCH, ZERO_INSTANCES);
    }

    if matches.len() > 1 {
        return ReuseDecision::new(BLOCKED, AMBIGUOUS);
    }

    let instance = matches[0];
    if options.code_reload_required {
        if instance.scene_dirty && !options.force_discard_dirty {
            return ReuseDecision::for_instance(instance, SAVE_FIRST, SCENE_DIRTY);
        }
        return ReuseDecision::for_instance(instance, RESTART, CODE_RELOAD);
    }
    if !options.replace_scene {
        return ReuseDecision::for_instance(instance, ATTACH, SCENE_PRESERVED);
    }
    if instance.scene_dirty {
        if !options.force_discard_dirty {
            return ReuseDecision::for_instance(instance, SAVE_FIRST, SCENE_DIRTY);
        }
        return ReuseDecision::for_instance(instance, NEW_SCENE, SCENE_DIRTY_FORCED);
    }
    ReuseDecision::for_instance(instance, NEW_SCENE, SCENE_CLEAN)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    const B: &str = "bbbbbbbb-cccc-4ddd-8eee-ffffffffffff";

    fn instance() -> ObservedInstance {
        ObservedInstance::new(A, "maya", 4101)
    }

    #[test]
    fn one_routable_instance_stays_on_same_process_and_id() {
        let decision = decide_instance_reuse(&[instance()], "maya", &DecideOptions::new());
        assert_eq!(decision.action, NEW_SCENE);
        assert_eq!(decision.instance_id.as_deref(), Some(A));
        assert_eq!(decision.pid, 4101);
        assert_eq!(decision.reason, SCENE_CLEAN);
    }

    #[test]
    fn attach_keeps_existing_scene() {
        let options = DecideOptions {
            replace_scene: false,
            ..DecideOptions::new()
        };
        let decision = decide_instance_reuse(&[instance()], "maya", &options);
        assert_eq!(decision.action, ATTACH);
        assert_eq!(decision.reason, SCENE_PRESERVED);
    }

    #[test]
    fn pinned_instance_is_used_even_when_others_exist() {
        let options = DecideOptions {
            pinned_instance_id: Some(B.to_owned()),
            ..DecideOptions::new()
        };
        let decision = decide_instance_reuse(
            &[instance(), ObservedInstance::new(B, "maya", 4202)],
            "maya",
            &options,
        );
        assert_eq!(decision.action, NEW_SCENE);
        assert_eq!(decision.pid, 4202);
    }

    #[test]
    fn pinned_unavailable_is_blocked_never_launches_replacement() {
        let options = DecideOptions {
            pinned_instance_id: Some(B.to_owned()),
            ..DecideOptions::new()
        };
        let decision = decide_instance_reuse(&[instance()], "maya", &options);
        assert_eq!(decision.action, BLOCKED);
        assert_eq!(decision.reason, PINNED_UNAVAILABLE);
        assert_eq!(decision.instance_id, None);
    }

    #[test]
    fn zero_instances_requests_launch() {
        let decision = decide_instance_reuse(&[], "maya", &DecideOptions::new());
        assert_eq!(decision.action, LAUNCH);
        assert_eq!(decision.reason, ZERO_INSTANCES);
    }

    #[test]
    fn ambiguous_instances_refuse_to_choose() {
        let decision = decide_instance_reuse(
            &[instance(), ObservedInstance::new(B, "maya", 4202)],
            "maya",
            &DecideOptions::new(),
        );
        assert_eq!(decision.action, BLOCKED);
        assert_eq!(decision.reason, AMBIGUOUS);
    }

    #[test]
    fn dirty_scene_is_saved_first() {
        let mut observed = instance();
        observed.scene_dirty = true;
        let decision = decide_instance_reuse(&[observed], "maya", &DecideOptions::new());
        assert_eq!(decision.action, SAVE_FIRST);
        assert_eq!(decision.reason, SCENE_DIRTY);
    }

    #[test]
    fn explicit_force_allows_discarding_dirty_scene() {
        let mut observed = instance();
        observed.scene_dirty = true;
        let options = DecideOptions {
            force_discard_dirty: true,
            ..DecideOptions::new()
        };
        let decision = decide_instance_reuse(&[observed], "maya", &options);
        assert_eq!(decision.action, NEW_SCENE);
        assert_eq!(decision.reason, SCENE_DIRTY_FORCED);
    }

    #[test]
    fn preserve_scene_wins_over_force_discard_on_dirty_scene() {
        let mut observed = instance();
        observed.scene_dirty = true;
        let options = DecideOptions {
            replace_scene: false,
            force_discard_dirty: true,
            ..DecideOptions::new()
        };
        let decision = decide_instance_reuse(&[observed], "maya", &options);
        assert_eq!(decision.action, ATTACH);
        assert_eq!(decision.reason, SCENE_PRESERVED);
    }

    #[test]
    fn dirty_scene_blocks_restart_until_saved_or_forced() {
        let mut observed = instance();
        observed.scene_dirty = true;
        let options = DecideOptions {
            code_reload_required: true,
            ..DecideOptions::new()
        };
        let decision = decide_instance_reuse(&[observed.clone()], "maya", &options);
        assert_eq!(decision.action, SAVE_FIRST);
        let options = DecideOptions {
            code_reload_required: true,
            force_discard_dirty: true,
            ..DecideOptions::new()
        };
        let forced = decide_instance_reuse(&[observed], "maya", &options);
        assert_eq!(forced.action, RESTART);
        assert_eq!(forced.reason, CODE_RELOAD);
    }

    #[test]
    fn code_reload_is_the_only_restart_reason() {
        let options = DecideOptions {
            code_reload_required: true,
            ..DecideOptions::new()
        };
        let decision = decide_instance_reuse(&[instance()], "maya", &options);
        assert_eq!(decision.action, RESTART);
        assert_eq!(decision.reason, CODE_RELOAD);
    }

    #[test]
    fn unroutable_instance_blocks_as_pending_registration() {
        let mut observed = instance();
        observed.routable = false;
        let decision = decide_instance_reuse(&[observed], "maya", &DecideOptions::new());
        assert_eq!(decision.action, BLOCKED);
        assert_eq!(decision.reason, PENDING_REGISTRATION);
        assert_eq!(decision.instance_id, None);
    }

    #[test]
    fn local_process_without_registration_blocks_as_pending() {
        let options = DecideOptions {
            local_processes: vec![ObservedProcess {
                dcc_type: "maya".to_owned(),
                pid: 4101,
            }],
            ..DecideOptions::new()
        };
        let decision = decide_instance_reuse(&[], "maya", &options);
        assert_eq!(decision.action, BLOCKED);
        assert_eq!(decision.reason, PENDING_REGISTRATION);
    }

    #[test]
    fn other_dcc_process_does_not_block() {
        let options = DecideOptions {
            local_processes: vec![ObservedProcess {
                dcc_type: "blender".to_owned(),
                pid: 4101,
            }],
            ..DecideOptions::new()
        };
        let decision = decide_instance_reuse(&[], "maya", &options);
        assert_eq!(decision.action, LAUNCH);
    }
}
