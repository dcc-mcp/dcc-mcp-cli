//! Recover a binding only for a DCC PID supplied by a selected live registry row.
use serde::Deserialize;

#[derive(Deserialize)]
struct InventoryRow {
    pid: Option<u32>,
    window_id: u64,
}

fn unique_main_root(
    rows: &[InventoryRow],
    pid: u32,
    validate: impl Fn(u64, u32) -> bool,
) -> Option<u64> {
    let mut roots = rows
        .iter()
        .filter(|row| row.pid == Some(pid) && row.window_id != 0)
        .map(|row| row.window_id)
        .filter(|hwnd| validate(*hwnd, pid));
    let root = roots.next()?;
    roots.all(|other| other == root).then_some(root)
}

#[cfg(windows)]
pub(super) async fn registered_process_root(pid: u32) -> Option<u64> {
    use std::{process::Stdio, time::Duration};
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    // Inventory is local and bounded. It neither starts a resident host nor
    // emits its own companion session while looking up the registered PID.
    let mut command = tokio::process::Command::new(crate::application::cua::resolve_binary().ok()?);
    command
        .args(["list", "--via", "local", "--on-screen", "--pid"])
        .arg(pid.to_string())
        .env("AGENT_BUDDY_MODE", "off")
        .env("DCC_BUDDY_MODE", "off")
        .creation_flags(CREATE_NO_WINDOW)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let output = tokio::time::timeout(Duration::from_secs(2), command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let rows: Vec<InventoryRow> = serde_json::from_slice(&output.stdout).ok()?;
    unique_main_root(&rows, pid, is_main_root)
}

#[cfg(windows)]
fn is_main_root(raw: u64, pid: u32) -> bool {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    let Ok(value) = usize::try_from(raw) else {
        return false;
    };
    let hwnd = value as HWND;
    let mut owner_pid = 0;
    // SAFETY: these Win32 queries accept opaque OS handles and fail for
    // invalid/destroyed windows. owner_pid is writable for the entire call.
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let extended = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        IsWindowVisible(hwnd) != 0
            && GetAncestor(hwnd, GA_ROOT) == hwnd
            && GetWindow(hwnd, GW_OWNER).is_null()
            && style & WS_CHILD == 0
            && style & WS_MAXIMIZEBOX != 0
            && extended & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) == 0
            && GetWindowThreadProcessId(hwnd, &mut owner_pid) != 0
            && owner_pid == pid
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inventory_requires_one_verified_root_of_the_selected_process() {
        let rows = serde_json::from_str::<Vec<InventoryRow>>(
            r#"[
            {"pid":15,"window_id":101}, {"pid":42,"window_id":102}, {"pid":42,"window_id":103}
        ]"#,
        )
        .unwrap();
        assert_eq!(
            unique_main_root(&rows, 42, |hwnd, _| hwnd == 103),
            Some(103)
        );
        assert_eq!(unique_main_root(&rows, 42, |_, _| true), None);
        assert_eq!(unique_main_root(&rows, 42, |hwnd, _| hwnd == 101), None);
        assert_eq!(unique_main_root(&rows, 99, |_, _| true), None);
    }
}
