//! Cross-process proof that identical project-bound launch requests converge.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use dcc_mcp_cli::application::instance_launch::{LifecycleStore, start_instance};
use dcc_mcp_cli::domain::start_instance::StartInstanceRequest;
use serde_json::Value;

const TEST_NAME: &str = "concurrent_identical_requests_converge_across_processes";
const HOST_FIXTURE_TEST: &str = "launched_host_fixture";
const WORKER_ENV: &str = "DCC_CLI_CONVERGENCE_WORKER";
const ROOT_ENV: &str = "DCC_CLI_CONVERGENCE_ROOT";
const HOST_MARKER_ENV: &str = "DCC_CLI_CONVERGENCE_HOST_MARKER";
const HOST_LIFETIME_ENV: &str = "DCC_CLI_CONVERGENCE_HOST_LIFETIME";
const RESULT_PREFIX: &str = "DCC_CLI_CONVERGENCE_RESULT=";

/// Benign test-owned process used as the launch-plan executable. It records
/// its launch and remains alive beyond the request timeout, so a follower
/// must observe a live pending owner rather than a dead PID.
#[test]
fn launched_host_fixture() {
    if std::env::var_os("DCC_MCP_START_OPERATION_ID").is_none() {
        return;
    }
    let marker = PathBuf::from(std::env::var_os(HOST_MARKER_ENV).expect("host marker env"));

    let mut marker_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&marker)
        .expect("open host launch marker");
    marker_file.write_all(b"launch\n").expect("record launch");
    marker_file.sync_all().expect("sync launch marker");

    drop(marker_file);
    let lifetime = PathBuf::from(std::env::var_os(HOST_LIFETIME_ENV).expect("host lifetime env"));
    wait_until(Duration::from_secs(45), || !lifetime.exists());
    std::env::set_current_dir(std::env::temp_dir()).expect("release fixture project directory");
    fs::write(marker.with_extension("released"), b"done").expect("acknowledge release");
}

/// The parent synchronizes two independent test processes at a barrier, then
/// has both call the same production entry point for the same project. Each
/// child uses its own filesystem-backed lifecycle store handle.
#[test]
fn concurrent_identical_requests_converge_across_processes() {
    if let Some(worker_id) = std::env::var_os(WORKER_ENV) {
        run_worker(worker_id.to_string_lossy().as_ref());
        return;
    }

    run_parent();
}

fn run_parent() {
    let fixture = tempfile::tempdir().expect("fixture tempdir");
    let root = fixture.path();
    let project = root.join("Project With Spaces");
    fs::create_dir_all(project.join("ProjectSettings")).expect("create project markers");
    fs::write(
        project.join("ProjectSettings").join("ProjectVersion.txt"),
        b"m_EditorVersion: 2022.3.10f1",
    )
    .expect("write project marker");

    let executable = std::env::current_exe().expect("integration test executable");
    let plan_dir = project.join(".dcc-mcp");
    fs::create_dir_all(&plan_dir).expect("create plan directory");
    let plan = serde_json::json!({
        "schema_version": 1,
        "dcc_type": "unity",
        "executable": executable.display().to_string(),
        "argv": [
            executable.display().to_string(),
            "--exact",
            HOST_FIXTURE_TEST,
            "--nocapture",
        ],
        "version": "2022.3.10f1",
        "project_markers": ["ProjectSettings/ProjectVersion.txt"],
    });
    fs::write(
        plan_dir.join("launch-plan.json"),
        serde_json::to_vec_pretty(&plan).expect("encode launch plan"),
    )
    .expect("write launch plan");

    let host_marker = root.join("host-launches.log");
    let host_lifetime = tempfile::NamedTempFile::new_in(root)
        .unwrap()
        .into_temp_path();
    let mut workers = [
        worker_command(root, "worker-a")
            .env(HOST_MARKER_ENV, &host_marker)
            .env(HOST_LIFETIME_ENV, host_lifetime.as_os_str())
            .spawn()
            .expect("spawn worker A"),
        worker_command(root, "worker-b")
            .env(HOST_MARKER_ENV, &host_marker)
            .env(HOST_LIFETIME_ENV, host_lifetime.as_os_str())
            .spawn()
            .expect("spawn worker B"),
    ];

    wait_until(Duration::from_secs(10), || {
        root.join("worker-a.ready").is_file() && root.join("worker-b.ready").is_file()
    });
    fs::write(root.join("workers.go"), b"go").expect("release workers");

    wait_for_workers(&mut workers);
    wait_until(Duration::from_secs(10), || {
        fs::metadata(&host_marker).is_ok_and(|m| m.len() >= b"launch\n".len() as u64)
    });
    drop(host_lifetime);
    wait_until(Duration::from_secs(10), || {
        host_marker.with_extension("released").is_file()
    });
    // A descendant can retain a worker's pipe handles on Windows. Both
    // workers have exited, so release the fixture before reading to EOF.
    let results: Vec<_> = workers
        .into_iter()
        .map(|worker| {
            parse_worker_result(&worker.wait_with_output().expect("collect worker output"))
        })
        .collect();
    let launches = fs::read_to_string(&host_marker).expect("read native launch count");
    assert_eq!(
        launches.lines().filter(|line| *line == "launch").count(),
        1,
        "exactly one process may launch; worker results: {results:#?}"
    );
    let launched = results
        .iter()
        .filter(|result| result["launched"] == true)
        .collect::<Vec<_>>();
    let converged = results
        .iter()
        .filter(|result| result["launched"] == false)
        .collect::<Vec<_>>();
    assert_eq!(launched.len(), 1, "worker results: {results:#?}");
    assert_eq!(converged.len(), 1, "worker results: {results:#?}");
    assert_eq!(converged[0]["blocking_state"], "adapter_bootstrap");
    assert_eq!(
        converged[0]["converged_on_operation_id"], launched[0]["operation_id"],
        "the follower must identify the winner across process boundaries"
    );

    let store = LifecycleStore::new(root);
    let owner = store
        .find_owned("unity", &project)
        .expect("read lifecycle index")
        .expect("one durable owner");
    assert_eq!(owner.operation_id, launched[0]["operation_id"]);
    assert!(owner.owned);
    assert!(owner.pid.is_some());
}

fn run_worker(worker_id: &str) {
    let root = PathBuf::from(std::env::var_os(ROOT_ENV).expect("worker root env"));
    let project = root.join("Project With Spaces");
    fs::write(root.join(format!("{worker_id}.ready")), b"ready").expect("record worker ready");
    wait_until(Duration::from_secs(10), || {
        root.join("workers.go").is_file()
    });

    let request = StartInstanceRequest {
        dcc_type: "unity".to_string(),
        project,
        launch_plan: None,
        version: None,
        wait_ready: false,
        timeout: Duration::from_millis(1_200),
        interval: Duration::from_millis(25),
        required: Vec::new(),
        authorized: true,
        dry_run: false,
        registry_dir: root.clone(),
        instance_id: None,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("worker runtime");
    let result = runtime
        .block_on(start_instance(request))
        .expect("start-instance result");
    println!("{RESULT_PREFIX}{}", serde_json::to_string(&result).unwrap());
}

fn worker_command(root: &Path, worker_id: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("integration test executable"));
    command
        .arg("--exact")
        .arg(TEST_NAME)
        .arg("--nocapture")
        .env_remove("DCC_MCP_START_OPERATION_ID")
        .env(WORKER_ENV, worker_id)
        .env(ROOT_ENV, root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn wait_for_workers(workers: &mut [Child]) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while workers.iter_mut().any(|worker| match worker.try_wait() {
        Ok(status) => status.is_none(),
        Err(error) => panic!("poll convergence worker: {error}"),
    }) && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(10));
    }
    if Instant::now() >= deadline {
        for worker in workers.iter_mut() {
            let _ = worker.kill();
            let _ = worker.wait();
        }
        panic!("convergence workers exceeded the 15 second deadline");
    }
}

fn parse_worker_result(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "worker failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let encoded = stdout
        .lines()
        .find_map(|line| line.strip_prefix(RESULT_PREFIX))
        .unwrap_or_else(|| panic!("worker result missing:\n{stdout}"));
    serde_json::from_str(encoded).expect("worker JSON result")
}

fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("condition was not met within {timeout:?}");
}
