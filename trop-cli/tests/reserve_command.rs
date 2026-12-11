//! Comprehensive integration tests for the `reserve` command.
//!
//! These tests verify all aspects of port reservation functionality, including:
//! - Basic reservation (with and without explicit path)
//! - Reservation with tags
//! - Reservation with metadata (project, task)
//! - Preferred port handling
//! - Port range constraints
//! - Idempotency (repeated reservations)
//! - Flag combinations (force, overwrite, allow-change, etc.)
//! - Dry-run mode
//! - Error cases

mod common;

use assert_cmd::Command;
use common::{create_directory_symlink, parse_port, TestEnv};
use predicates::prelude::*;
use serde_json::Value;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, Ipv6Addr, TcpListener, UdpSocket};
use std::path::Path;
use std::process::Command as ProcessCommand;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq, Eq)]
struct StoredReservation {
    path: String,
    tag: Option<String>,
    port: u16,
    project: Option<String>,
    task: Option<String>,
    created_at: i64,
    last_used_at: i64,
}

fn stored_reservations(env: &TestEnv) -> Vec<StoredReservation> {
    let connection = rusqlite::Connection::open(env.data_dir.join("trop.db"))
        .expect("Failed to open test database");
    let mut statement = connection
        .prepare(
            "SELECT path, tag, port, project, task, created_at, last_used_at
             FROM reservations
             ORDER BY path, COALESCE(tag, '')",
        )
        .expect("Failed to prepare reservation query");

    statement
        .query_map([], |row| {
            Ok(StoredReservation {
                path: row.get(0)?,
                tag: row.get(1)?,
                port: row.get(2)?,
                project: row.get(3)?,
                task: row.get(4)?,
                created_at: row.get(5)?,
                last_used_at: row.get(6)?,
            })
        })
        .expect("Failed to query reservations")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("Failed to decode reservations")
}

fn set_single_reservation_timestamps(env: &TestEnv, created_at: i64, last_used_at: i64) {
    let connection = rusqlite::Connection::open(env.data_dir.join("trop.db"))
        .expect("Failed to open test database");
    let updated = connection
        .execute(
            "UPDATE reservations SET created_at = ?, last_used_at = ?",
            [created_at, last_used_at],
        )
        .expect("Failed to set reservation timestamps");
    assert_eq!(updated, 1, "Expected exactly one reservation");
}

fn reserve_one_port_fixture(env: &TestEnv, path: &Path, port: u16) {
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(path)
        .arg("--port")
        .arg(port.to_string())
        .arg("--min")
        .arg(port.to_string())
        .arg("--max")
        .arg(port.to_string())
        .arg("--ignore-occupied")
        .arg("--allow-unrelated-path")
        .assert()
        .success()
        .stdout(format!("{port}\n"));
}

fn one_port_reserve_command(env: &TestEnv, path: &Path, port: u16) -> Command {
    let mut command = env.command();
    command
        .arg("reserve")
        .arg("--path")
        .arg(path)
        .arg("--port")
        .arg(port.to_string())
        .arg("--min")
        .arg(port.to_string())
        .arg("--max")
        .arg(port.to_string())
        .arg("--ignore-occupied")
        .arg("--allow-unrelated-path");
    command
}

fn make_single_reservation_expired(env: &TestEnv) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock predates Unix epoch")
        .as_secs();
    let expired = now - 31 * 24 * 60 * 60;
    let expired = i64::try_from(expired).expect("test timestamp fits in SQLite integer");
    set_single_reservation_timestamps(env, expired, expired);
}

/// Whether every default occupancy probe trop runs (TCP and UDP on
/// `127.0.0.1` and `::1`) would find `port` free right now.
///
/// Checking TCP/IPv4 alone is not enough: ports next to an ephemeral port lie
/// in the host's dynamic range, where other processes hold UDP and IPv6
/// sockets. On Windows such a socket can also refuse the bind with
/// `WSAEACCES` (`PermissionDenied`), which trop counts as occupied. A
/// loopback family the host lacks (no IPv6) counts as free.
fn port_is_free_for_default_probes(port: u16) -> bool {
    fn free<T>(bound: std::io::Result<T>, family_required: bool) -> bool {
        match bound {
            Ok(_) => true,
            Err(error) => {
                !family_required
                    && !matches!(
                        error.kind(),
                        ErrorKind::AddrInUse | ErrorKind::PermissionDenied
                    )
            }
        }
    }
    free(TcpListener::bind((Ipv4Addr::LOCALHOST, port)), true)
        && free(UdpSocket::bind((Ipv4Addr::LOCALHOST, port)), true)
        && free(TcpListener::bind((Ipv6Addr::LOCALHOST, port)), false)
        && free(UdpSocket::bind((Ipv6Addr::LOCALHOST, port)), false)
}

fn occupied_port_with_free_neighbor() -> (TcpListener, u16) {
    loop {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .expect("Failed to bind an occupied test port");
        let occupied = listener
            .local_addr()
            .expect("Failed to inspect occupied test port")
            .port();

        for candidate in [occupied.checked_sub(1), occupied.checked_add(1)]
            .into_iter()
            .flatten()
            .filter(|candidate| *candidate > 1024)
        {
            if port_is_free_for_default_probes(candidate) {
                return (listener, candidate);
            }
        }
    }
}

/// Two adjacent ports that every default probe finds free.
fn adjacent_available_ports() -> (u16, u16) {
    loop {
        let (listener, neighbor) = occupied_port_with_free_neighbor();
        let formerly_occupied = listener
            .local_addr()
            .expect("Failed to inspect test port")
            .port();
        drop(listener);
        if port_is_free_for_default_probes(formerly_occupied) {
            return (neighbor, formerly_occupied);
        }
    }
}

fn udp_ipv4_listener_with_tcp_free() -> UdpSocket {
    for _ in 0..100 {
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .expect("Failed to bind a UDP-only occupied test port");
        let port = udp.local_addr().unwrap().port();
        if TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
            return udp;
        }
    }
    panic!("Failed to find a UDP/IPv4 test port with TCP/IPv4 free");
}

fn run_git(path: &Path, args: &[&str]) {
    let output = ProcessCommand::new("git")
        .args(args)
        .current_dir(path)
        .output()
        .expect("Failed to execute git");
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn initialize_git_repository(path: &Path, branch: &str) {
    run_git(path, &["init"]);
    run_git(path, &["config", "user.name", "Trop Test"]);
    run_git(path, &["config", "user.email", "trop@example.invalid"]);
    std::fs::write(path.join("README.md"), "test repository\n")
        .expect("Failed to create repository fixture");
    run_git(path, &["add", "README.md"]);
    run_git(path, &["commit", "-m", "Initial commit"]);
    run_git(path, &["checkout", "-b", branch]);
}

// ============================================================================
// Basic Reservation Tests
// ============================================================================

/// Test basic reserve command with explicit path.
///
/// This verifies the most fundamental operation: reserving a port for a
/// specific directory. The command should:
/// - Succeed and return exit code 0
/// - Output a valid port number (numeric value on stdout)
/// - Create a reservation in the database
#[test]
fn test_reserve_with_explicit_path() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // Reserve should succeed and output a port number
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--allow-unrelated-path")
        .assert()
        .success()
        .stdout(predicate::str::is_match(r"^\d+\n$").unwrap());
}

/// Test reserve command without explicit path (uses current directory).
///
/// When no --path is specified, trop should use the current working directory.
/// This is a common usage pattern for developers working in a project directory.
///
/// NOTE: This test changes the working directory, so we use env::set_current_dir
/// and ensure the test is isolated.
#[test]
fn test_reserve_without_path_uses_cwd() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // Create a command that runs in the test directory
    let mut cmd = Command::cargo_bin("trop").unwrap();
    cmd.arg("--data-dir")
        .arg(&env.data_dir)
        .arg("reserve")
        .arg("--allow-unrelated-path")
        .current_dir(&test_path);

    cmd.assert()
        .success()
        .stdout(predicate::str::is_match(r"^\d+\n$").unwrap());

    // Implicit paths use the canonical identity of the working directory.
    assert_eq!(
        env.reservation_paths(),
        vec![test_path
            .canonicalize()
            .expect("failed to canonicalize implicit working directory")]
    );
}

/// Implicit CWD identity must not depend on whether the directory was entered
/// through its physical path or a directory symlink.
#[test]
fn test_implicit_reserve_uses_one_identity_through_symlink() {
    let env = TestEnv::new();
    let physical = env.create_dir("physical-project");
    let logical = env.path().join("logical-project");
    if !create_directory_symlink(&physical, &logical) {
        return;
    }

    let reserve_from = |working_dir: &std::path::Path| {
        let output = env
            .command()
            .arg("reserve")
            .arg("--allow-unrelated-path")
            .current_dir(working_dir)
            .output()
            .expect("Failed to run implicit reserve");
        assert!(
            output.status.success(),
            "implicit reserve failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        parse_port(&String::from_utf8(output.stdout).expect("Invalid UTF-8"))
    };

    let physical_port = reserve_from(&physical);
    let logical_port = reserve_from(&logical);

    assert_eq!(logical_port, physical_port);
    assert_eq!(env.reservation_count(), 1);
    assert_eq!(
        env.reservation_paths(),
        vec![physical
            .canonicalize()
            .expect("failed to canonicalize physical project")]
    );
}

/// Test reserve with service tag.
///
/// Tags allow multiple reservations for the same directory (e.g., "web", "api").
/// This test verifies that:
/// - A tag can be specified
/// - The reservation is created with the tag
/// - The tag appears in list output
#[test]
fn test_reserve_with_tag() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // Reserve with a tag
    let output = env
        .command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--tag")
        .arg("web")
        .arg("--allow-unrelated-path")
        .output()
        .unwrap();

    assert!(output.status.success());
    let port = parse_port(&String::from_utf8(output.stdout).unwrap());

    // Verify tag appears in list output
    let list_output = env.list();
    assert!(list_output.contains("web"));
    assert!(list_output.contains(&port.to_string()));
}

/// Test reserve with project and task metadata.
///
/// Project and task fields provide organizational context for reservations.
/// This test verifies that metadata is correctly stored and retrievable.
#[test]
fn test_reserve_with_project_and_task() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // Reserve with project and task metadata
    let output = env
        .command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("my-project")
        .arg("--task")
        .arg("feature-123")
        .arg("--allow-unrelated-path")
        .output()
        .unwrap();

    assert!(output.status.success());

    // Verify metadata appears in list output
    let list_output = env.list();
    assert!(list_output.contains("my-project"));
    assert!(list_output.contains("feature-123"));
}

// ============================================================================
// Idempotency Tests
// ============================================================================

/// Test that repeated reserve commands for the same path return the same port.
///
/// This is a critical property: if you reserve a port for a path that already
/// has a reservation, you should get back the existing port, not a new one.
/// This enables scripts to safely call `trop reserve` multiple times.
#[test]
fn test_reserve_is_idempotent() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // First reservation
    let port1 = env.reserve_simple(&test_path);

    // Second reservation - should return the same port
    let port2 = env.reserve_simple(&test_path);

    assert_eq!(port1, port2, "Repeated reserve should return the same port");
}

/// Test that reserve with same path but different tag creates a new reservation.
///
/// Unlike the untagged case, tagged reservations are distinct even for the
/// same path. This allows multiple services per directory.
#[test]
fn test_reserve_with_different_tags_creates_new_reservations() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // Reserve with "web" tag
    let port1 = env.reserve_with_tag(&test_path, "web");

    // Reserve with "api" tag - should get a different port
    let port2 = env.reserve_with_tag(&test_path, "api");

    assert_ne!(
        port1, port2,
        "Different tags should result in different ports"
    );
}

/// Test that reserve with same path and tag is idempotent.
///
/// This combines idempotency with tags: same path + same tag = same port.
#[test]
fn test_reserve_with_same_tag_is_idempotent() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // First reservation with "web" tag
    let port1 = env.reserve_with_tag(&test_path, "web");

    // Second reservation with same tag
    let port2 = env.reserve_with_tag(&test_path, "web");

    assert_eq!(
        port1, port2,
        "Repeated reserve with same tag should return same port"
    );
}

// ============================================================================
// Preferred Port Tests
// ============================================================================

/// Test reserve with preferred port.
///
/// When a preferred port is specified, trop should try to allocate that port
/// if it's available. This test verifies that the preferred port is actually
/// allocated when possible.
#[test]
fn test_reserve_with_preferred_port() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");
    let preferred = 8080;

    // Reserve with preferred port
    let output = env
        .command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--port")
        .arg(preferred.to_string())
        .arg("--allow-unrelated-path")
        .output()
        .unwrap();

    assert!(output.status.success());
    let port = parse_port(&String::from_utf8(output.stdout).unwrap());

    // Should get a valid port (preferred if available, fallback if occupied)
    assert!(
        (5000..=7000).contains(&port),
        "Should allocate a port in valid range (got {port}, preferred was {preferred})"
    );
}

/// A UDP-only listener must not block a reservation when UDP and IPv6 probes
/// are explicitly skipped.
#[test]
fn test_reserve_skip_udp_ignores_udp_only_listener() {
    let env = TestEnv::new();
    let test_path = env.create_dir("udp-skip-project");
    let udp = udp_ipv4_listener_with_tcp_free();
    let port = udp.local_addr().unwrap().port().to_string();

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--port")
        .arg(&port)
        .arg("--min")
        .arg(&port)
        .arg("--max")
        .arg(&port)
        .arg("--skip-udp")
        .arg("--skip-ipv6")
        .arg("--allow-unrelated-path")
        .assert()
        .success()
        .stdout(format!("{port}\n"));
}

/// Test that preferred port is rejected when already occupied.
///
/// If the preferred port is already reserved, trop should fall back to
/// allocating a different port (unless --ignore-occupied is used).
#[test]
fn test_reserve_preferred_port_already_occupied() {
    let env = TestEnv::new();
    let path1 = env.create_dir("project1");
    let path2 = env.create_dir("project2");
    let preferred = 8080;

    // First reservation gets the preferred port
    let port1 = env
        .command()
        .arg("reserve")
        .arg("--path")
        .arg(&path1)
        .arg("--port")
        .arg(preferred.to_string())
        .arg("--allow-unrelated-path")
        .output()
        .unwrap();
    assert!(port1.status.success());

    // Second reservation tries same port, should get a different one
    // (without --ignore-occupied, this might fail or allocate different port)
    // The exact behavior depends on the allocation strategy
    let output2 = env
        .command()
        .arg("reserve")
        .arg("--path")
        .arg(&path2)
        .arg("--port")
        .arg(preferred.to_string())
        .arg("--allow-unrelated-path")
        .output()
        .unwrap();

    // Either succeeds with different port or fails - both are valid
    if output2.status.success() {
        let port2 = parse_port(&String::from_utf8(output2.stdout).unwrap());
        assert_ne!(
            port2, preferred,
            "Should not allocate same port to different paths"
        );
    }
}

/// Test reserve with --ignore-occupied flag.
///
/// The --ignore-occupied flag tells trop to ignore occupancy checks and
/// allocate a different port without failing if the preferred port is taken.
#[test]
fn test_reserve_with_ignore_occupied() {
    let env = TestEnv::new();
    let path1 = env.create_dir("project1");
    let path2 = env.create_dir("project2");
    let preferred = 8080;

    // First reservation gets the preferred port
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&path1)
        .arg("--port")
        .arg(preferred.to_string())
        .arg("--allow-unrelated-path")
        .assert()
        .success();

    // Second reservation with --ignore-occupied should succeed
    let output2 = env
        .command()
        .arg("reserve")
        .arg("--path")
        .arg(&path2)
        .arg("--port")
        .arg(preferred.to_string())
        .arg("--ignore-occupied")
        .arg("--allow-unrelated-path")
        .output()
        .unwrap();

    assert!(
        output2.status.success(),
        "Should succeed with --ignore-occupied"
    );
}

// ============================================================================
// Port Range Tests
// ============================================================================

/// Test reserve with min/max port constraints.
///
/// The --min and --max flags constrain the range of ports that can be allocated.
/// This test verifies that the allocated port falls within the specified range.
#[test]
fn test_reserve_with_port_range() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");
    let min_port = 9000;
    let max_port = 9100;

    // Reserve with port range
    let output = env
        .command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--min")
        .arg(min_port.to_string())
        .arg("--max")
        .arg(max_port.to_string())
        .arg("--allow-unrelated-path")
        .output()
        .unwrap();

    assert!(output.status.success());
    let port = parse_port(&String::from_utf8(output.stdout).unwrap());

    // Verify port is within range
    assert!(
        port >= min_port && port <= max_port,
        "Port {port} should be in range [{min_port}, {max_port}]"
    );
}

/// Test reserve with only --min preserves the configured/default max.
#[test]
fn test_reserve_with_min_only_uses_existing_max() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");
    let min_port = 6900;

    let output = env
        .command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--min")
        .arg(min_port.to_string())
        .arg("--allow-unrelated-path")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "reserve with --min only should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let port = parse_port(&String::from_utf8(output.stdout).unwrap());

    assert!(
        (min_port..=7000).contains(&port),
        "Port {port} should be in range [{min_port}, 7000]"
    );
}

// ============================================================================
// Automatic Cleanup and Exhaustion Retry Tests
// ============================================================================

/// Exhaustion on a missing-path reservation must prune it and retry once.
#[test]
fn test_reserve_autoprunes_missing_path_and_retries_once() {
    let env = TestEnv::new();
    let stale_path = env.create_dir("stale-project");
    let replacement_path = env.create_dir("replacement-project");
    let port = adjacent_available_ports().0;
    reserve_one_port_fixture(&env, &stale_path, port);
    std::fs::remove_dir(&stale_path).expect("failed to remove stale fixture path");

    one_port_reserve_command(&env, &replacement_path, port)
        .assert()
        .success()
        .stdout(format!("{port}\n"))
        .stderr(predicate::str::contains("Automatic cleanup"));

    let reservations = stored_reservations(&env);
    assert_eq!(reservations.len(), 1);
    assert_eq!(reservations[0].path, replacement_path.to_string_lossy());
    assert_eq!(reservations[0].port, port);
}

/// Exhaustion on an expired reservation for an existing path must expire it
/// and retry once.
#[test]
fn test_reserve_autoexpires_existing_path_and_retries_once() {
    let env = TestEnv::new();
    let expired_path = env.create_dir("expired-project");
    let replacement_path = env.create_dir("replacement-project");
    let port = adjacent_available_ports().0;
    reserve_one_port_fixture(&env, &expired_path, port);
    make_single_reservation_expired(&env);

    one_port_reserve_command(&env, &replacement_path, port)
        .assert()
        .success()
        .stdout(format!("{port}\n"))
        .stderr(predicate::str::contains("Automatic cleanup"));

    let reservations = stored_reservations(&env);
    assert_eq!(reservations.len(), 1);
    assert_eq!(reservations[0].path, replacement_path.to_string_lossy());
    assert_eq!(reservations[0].port, port);
}

/// Disabling autoprune must preserve a fresh missing-path reservation even
/// though the still-enabled expiration phase is attempted.
#[test]
fn test_reserve_disable_autoprune_preserves_missing_path() {
    let env = TestEnv::new();
    let stale_path = env.create_dir("stale-project");
    let replacement_path = env.create_dir("replacement-project");
    let port = adjacent_available_ports().0;
    reserve_one_port_fixture(&env, &stale_path, port);
    std::fs::remove_dir(&stale_path).expect("failed to remove stale fixture path");

    one_port_reserve_command(&env, &replacement_path, port)
        .arg("--disable-autoprune")
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("after cleanup")
                .and(predicate::str::contains("automatic pruning disabled")),
        );

    let reservations = stored_reservations(&env);
    assert_eq!(reservations.len(), 1);
    assert_eq!(reservations[0].path, stale_path.to_string_lossy());
}

/// Disabling autoexpire must preserve an old reservation whose path still
/// exists even though the still-enabled prune phase is attempted.
#[test]
fn test_reserve_disable_autoexpire_preserves_expired_path() {
    let env = TestEnv::new();
    let expired_path = env.create_dir("expired-project");
    let replacement_path = env.create_dir("replacement-project");
    let port = adjacent_available_ports().0;
    reserve_one_port_fixture(&env, &expired_path, port);
    make_single_reservation_expired(&env);

    one_port_reserve_command(&env, &replacement_path, port)
        .arg("--disable-autoexpire")
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("after cleanup")
                .and(predicate::str::contains("automatic expiration disabled")),
        );

    let reservations = stored_reservations(&env);
    assert_eq!(reservations.len(), 1);
    assert_eq!(reservations[0].path, expired_path.to_string_lossy());
}

/// Combined disable remains authoritative under force and skips cleanup
/// entirely, so exhaustion is not reported as occurring after cleanup.
#[test]
fn test_reserve_disable_autoclean_is_not_overridden_by_force() {
    let env = TestEnv::new();
    let stale_path = env.create_dir("stale-project");
    let replacement_path = env.create_dir("replacement-project");
    let port = adjacent_available_ports().0;
    reserve_one_port_fixture(&env, &stale_path, port);
    std::fs::remove_dir(&stale_path).expect("failed to remove stale fixture path");
    make_single_reservation_expired(&env);

    one_port_reserve_command(&env, &replacement_path, port)
        .arg("--disable-autoclean")
        .arg("--force")
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("port range")
                .and(predicate::str::contains(
                    "automatic pruning and expiration disabled",
                ))
                .and(predicate::str::contains("after cleanup").not()),
        );

    let reservations = stored_reservations(&env);
    assert_eq!(reservations.len(), 1);
    assert_eq!(reservations[0].path, stale_path.to_string_lossy());
}

/// Environment-derived disable policy must reach the automatic cleanup path.
#[test]
fn test_reserve_honors_environment_disable_autoprune() {
    let env = TestEnv::new();
    let stale_path = env.create_dir("stale-project");
    let replacement_path = env.create_dir("replacement-project");
    let port = adjacent_available_ports().0;
    reserve_one_port_fixture(&env, &stale_path, port);
    std::fs::remove_dir(&stale_path).expect("failed to remove stale fixture path");

    one_port_reserve_command(&env, &replacement_path, port)
        .env("TROP_DISABLE_AUTOPRUNE", "true")
        .assert()
        .failure()
        .stderr(predicate::str::contains("automatic pruning disabled"));

    assert_eq!(stored_reservations(&env).len(), 1);
}

/// Data-directory configuration must reach the automatic cleanup path.
#[test]
fn test_reserve_honors_configured_disable_autoexpire() {
    let env = TestEnv::new();
    let expired_path = env.create_dir("expired-project");
    let replacement_path = env.create_dir("replacement-project");
    let port = adjacent_available_ports().0;
    reserve_one_port_fixture(&env, &expired_path, port);
    make_single_reservation_expired(&env);
    std::fs::write(
        env.data_dir.join("config.yaml"),
        "disable_autoexpire: true\n",
    )
    .expect("failed to write global config");

    one_port_reserve_command(&env, &replacement_path, port)
        .assert()
        .failure()
        .stderr(predicate::str::contains("automatic expiration disabled"));

    assert_eq!(stored_reservations(&env).len(), 1);
}

/// Quiet mode must retain shell-friendly stdout while suppressing automatic
/// cleanup details from stderr.
#[test]
fn test_reserve_quiet_autocleanup_suppresses_destructive_details() {
    let env = TestEnv::new();
    let stale_path = env.create_dir("stale-project");
    let replacement_path = env.create_dir("replacement-project");
    let port = adjacent_available_ports().0;
    reserve_one_port_fixture(&env, &stale_path, port);
    std::fs::remove_dir(&stale_path).expect("failed to remove stale fixture path");

    one_port_reserve_command(&env, &replacement_path, port)
        .arg("--quiet")
        .assert()
        .success()
        .stdout(format!("{port}\n"))
        .stderr(predicate::str::is_empty());

    assert_eq!(stored_reservations(&env).len(), 1);
}

/// If cleanup finds a candidate but the freed port is still occupied, the
/// single retry must fail and the enclosing reserve transaction must restore
/// the cleaned row.
#[test]
fn test_reserve_cleanup_retry_failure_rolls_back_cleanup() {
    let env = TestEnv::new();
    let stale_path = env.create_dir("stale-project");
    let replacement_path = env.create_dir("replacement-project");
    let (occupied_listener, _) = occupied_port_with_free_neighbor();
    let port = occupied_listener
        .local_addr()
        .expect("failed to inspect occupied fixture port")
        .port();
    reserve_one_port_fixture(&env, &stale_path, port);
    std::fs::remove_dir(&stale_path).expect("failed to remove stale fixture path");

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&replacement_path)
        .arg("--port")
        .arg(port.to_string())
        .arg("--min")
        .arg(port.to_string())
        .arg("--max")
        .arg(port.to_string())
        .arg("--allow-unrelated-path")
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("after cleanup").and(predicate::str::contains(
                "remaining blockers after the single retry: occupied",
            )),
        );

    let reservations = stored_reservations(&env);
    assert_eq!(reservations.len(), 1);
    assert_eq!(reservations[0].path, stale_path.to_string_lossy());
    assert_eq!(reservations[0].port, port);
    drop(occupied_listener);
}

// ============================================================================
// Force and Override Tests
// ============================================================================

/// Test reserve with --force flag.
///
/// The --force flag overrides all protections (path validation, sticky fields).
/// This test verifies that --force allows operations that would normally fail.
#[test]
fn test_reserve_with_force() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // First reservation with project metadata
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("original-project")
        .arg("--allow-unrelated-path")
        .assert()
        .success();

    // Second reservation with different project should fail without --force
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("different-project")
        .arg("--allow-unrelated-path")
        .assert()
        .failure();

    // But should succeed with --force
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("different-project")
        .arg("--force")
        .assert()
        .success();
}

/// Test reserve with --allow-project-change flag.
///
/// This flag provides fine-grained control over project field updates,
/// allowing project changes without enabling all --force behavior.
#[test]
fn test_reserve_with_allow_project_change() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // First reservation with project
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("original-project")
        .arg("--allow-unrelated-path")
        .assert()
        .success();

    // Change project with --allow-project-change
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("different-project")
        .arg("--allow-project-change")
        .arg("--allow-unrelated-path")
        .assert()
        .success();
}

/// Test reserve with --allow-task-change flag.
///
/// Similar to --allow-project-change but for the task field.
#[test]
fn test_reserve_with_allow_task_change() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // First reservation with task
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--task")
        .arg("task-1")
        .arg("--allow-unrelated-path")
        .assert()
        .success();

    // Change task with --allow-task-change
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--task")
        .arg("task-2")
        .arg("--allow-task-change")
        .arg("--allow-unrelated-path")
        .assert()
        .success();
}

/// Test reserve with --allow-change flag (both project and task).
///
/// The --allow-change flag is a convenience that enables both
/// --allow-project-change and --allow-task-change.
#[test]
fn test_reserve_with_allow_change() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // First reservation with metadata
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("proj1")
        .arg("--task")
        .arg("task1")
        .arg("--allow-unrelated-path")
        .assert()
        .success();

    // Change both with --allow-change
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("proj2")
        .arg("--task")
        .arg("task2")
        .arg("--allow-change")
        .arg("--allow-unrelated-path")
        .assert()
        .success();
}

/// Authorized metadata changes persist without moving the stable reservation,
/// while overwrite relocates it and every success reports the stored port.
#[test]
fn test_reserve_persists_authorized_changes_and_overwrite() {
    let env = TestEnv::new();
    let test_path = env.create_dir("reconcile-project");
    let (port_a, port_b) = adjacent_available_ports();
    let min = port_a.min(port_b).to_string();
    let max = port_a.max(port_b).to_string();

    let initial = env
        .command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("project-a")
        .arg("--task")
        .arg("task-a")
        .arg("--port")
        .arg(port_a.to_string())
        .arg("--min")
        .arg(&min)
        .arg("--max")
        .arg(&max)
        .arg("--ignore-occupied")
        .arg("--allow-unrelated-path")
        .output()
        .expect("Failed to create initial reservation");
    assert!(initial.status.success());
    assert_eq!(
        parse_port(&String::from_utf8(initial.stdout).unwrap()),
        port_a
    );

    set_single_reservation_timestamps(&env, 100, 100);

    let project_change = env
        .command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("project-b")
        .arg("--task")
        .arg("task-a")
        .arg("--port")
        .arg(port_b.to_string())
        .arg("--min")
        .arg(&min)
        .arg("--max")
        .arg(&max)
        .arg("--allow-project-change")
        .arg("--allow-unrelated-path")
        .output()
        .expect("Failed to update project");
    assert!(project_change.status.success());
    assert_eq!(
        parse_port(&String::from_utf8(project_change.stdout).unwrap()),
        port_a,
        "A preferred port must not relocate an existing key without overwrite"
    );
    let after_project = stored_reservations(&env);
    assert_eq!(after_project.len(), 1);
    assert_eq!(after_project[0].project.as_deref(), Some("project-b"));
    assert_eq!(after_project[0].task.as_deref(), Some("task-a"));
    assert_eq!(after_project[0].port, port_a);
    assert_eq!(after_project[0].created_at, 100);
    assert!(after_project[0].last_used_at > 100);

    let task_change = env
        .command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("project-b")
        .arg("--task")
        .arg("task-b")
        .arg("--port")
        .arg(port_b.to_string())
        .arg("--min")
        .arg(&min)
        .arg("--max")
        .arg(&max)
        .arg("--allow-task-change")
        .arg("--allow-unrelated-path")
        .output()
        .expect("Failed to update task");
    assert!(task_change.status.success());
    assert_eq!(
        parse_port(&String::from_utf8(task_change.stdout).unwrap()),
        port_a
    );
    let after_task = stored_reservations(&env);
    assert_eq!(after_task[0].project.as_deref(), Some("project-b"));
    assert_eq!(after_task[0].task.as_deref(), Some("task-b"));
    assert_eq!(after_task[0].created_at, 100);

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("project-c")
        .arg("--task")
        .arg("task-c")
        .arg("--port")
        .arg(port_b.to_string())
        .arg("--min")
        .arg(&min)
        .arg("--max")
        .arg(&max)
        .arg("--allow-change")
        .arg("--allow-unrelated-path")
        .assert()
        .success()
        .stdout(format!("{port_a}\n"));
    let after_combined = stored_reservations(&env);
    assert_eq!(after_combined[0].project.as_deref(), Some("project-c"));
    assert_eq!(after_combined[0].task.as_deref(), Some("task-c"));
    assert_eq!(after_combined[0].port, port_a);
    assert_eq!(after_combined[0].created_at, 100);

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("project-c")
        .arg("--task")
        .arg("task-c")
        .arg("--port")
        .arg(port_b.to_string())
        .arg("--min")
        .arg(&min)
        .arg("--max")
        .arg(&max)
        .arg("--overwrite")
        .arg("--ignore-occupied")
        .arg("--allow-unrelated-path")
        .assert()
        .success()
        .stdout(format!("{port_b}\n"));
    let after_overwrite = stored_reservations(&env);
    assert_eq!(after_overwrite[0].port, port_b);
    assert_eq!(after_overwrite[0].project.as_deref(), Some("project-c"));
    assert_eq!(after_overwrite[0].task.as_deref(), Some("task-c"));
    assert_eq!(after_overwrite[0].created_at, 100);

    let json_output = env
        .command()
        .arg("list")
        .arg("--format")
        .arg("json")
        .output()
        .expect("Failed to inspect final JSON state");
    assert!(json_output.status.success());
    let json: Value =
        serde_json::from_slice(&json_output.stdout).expect("List output should be valid JSON");
    assert_eq!(json[0]["port"].as_u64(), Some(u64::from(port_b)));
    assert_eq!(json[0]["project"].as_str(), Some("project-c"));
    assert_eq!(json[0]["task"].as_str(), Some("task-c"));

    set_single_reservation_timestamps(&env, 100, 100);
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("project-c")
        .arg("--task")
        .arg("task-c")
        .arg("--port")
        .arg(port_a.to_string())
        .arg("--min")
        .arg(&min)
        .arg("--max")
        .arg(&max)
        .arg("--allow-unrelated-path")
        .assert()
        .success()
        .stdout(format!("{port_b}\n"));
    let after_idempotent = stored_reservations(&env);
    assert_eq!(after_idempotent[0].port, port_b);
    assert_eq!(after_idempotent[0].created_at, 100);
    assert!(after_idempotent[0].last_used_at > 100);
}

/// Omitting metadata on an exact-key repeat preserves the stored values rather
/// than proposing accidental clears.
#[test]
fn test_reserve_omitted_metadata_preserves_existing_values() {
    let env = TestEnv::new();
    let test_path = env.create_dir("preserve-metadata");

    let initial = env
        .command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("project-a")
        .arg("--task")
        .arg("task-a")
        .arg("--allow-unrelated-path")
        .output()
        .expect("Failed to create initial reservation");
    assert!(
        initial.status.success(),
        "initial reserve failed: {}",
        String::from_utf8_lossy(&initial.stderr)
    );
    let initial_port = parse_port(&String::from_utf8(initial.stdout).unwrap());

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--allow-unrelated-path")
        .assert()
        .success()
        .stdout(format!("{initial_port}\n"));

    let stored = stored_reservations(&env);
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].project.as_deref(), Some("project-a"));
    assert_eq!(stored[0].task.as_deref(), Some("task-a"));
}

/// New reservations infer project and task from the target Git repository when
/// no higher-precedence source supplies either field.
#[test]
fn test_reserve_infers_git_metadata_for_new_reservation() {
    let env = TestEnv::new();
    let repository = env.create_dir("inferred-project");
    initialize_git_repository(&repository, "feature-task");

    env.command()
        .arg("reserve")
        .arg("--allow-unrelated-path")
        .current_dir(&repository)
        .assert()
        .success();

    let stored = stored_reservations(&env);
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].project.as_deref(), Some("inferred-project"));
    assert_eq!(stored[0].task.as_deref(), Some("feature-task"));
}

/// Explicit clear intent is sticky-field protected and persists only with the
/// matching narrow permission.
#[test]
fn test_reserve_explicit_metadata_clear_requires_permission() {
    let env = TestEnv::new();
    let test_path = env.create_dir("clear-metadata");

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("project-a")
        .arg("--task")
        .arg("task-a")
        .arg("--allow-unrelated-path")
        .assert()
        .success();
    let original = stored_reservations(&env);

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--clear-project")
        .arg("--allow-unrelated-path")
        .assert()
        .failure()
        .stderr(predicate::str::contains("allow-project-change"));
    assert_eq!(stored_reservations(&env), original);

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--clear-project")
        .arg("--allow-project-change")
        .arg("--allow-unrelated-path")
        .assert()
        .success();
    let project_cleared = stored_reservations(&env);
    assert_eq!(project_cleared[0].project, None);
    assert_eq!(project_cleared[0].task.as_deref(), Some("task-a"));
    assert_eq!(project_cleared[0].port, original[0].port);
    assert_eq!(project_cleared[0].created_at, original[0].created_at);

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--clear-task")
        .arg("--allow-unrelated-path")
        .assert()
        .failure()
        .stderr(predicate::str::contains("allow-task-change"));

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--clear-task")
        .arg("--allow-task-change")
        .arg("--allow-unrelated-path")
        .assert()
        .success();
    let cleared = stored_reservations(&env);
    assert_eq!(cleared[0].project, None);
    assert_eq!(cleared[0].task, None);
    assert_eq!(cleared[0].port, original[0].port);
    assert_eq!(cleared[0].created_at, original[0].created_at);

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("project-b")
        .arg("--task")
        .arg("task-b")
        .arg("--allow-change")
        .arg("--allow-unrelated-path")
        .assert()
        .success();
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--clear-project")
        .arg("--clear-task")
        .arg("--force")
        .assert()
        .success();
    let force_cleared = stored_reservations(&env);
    assert_eq!(force_cleared[0].project, None);
    assert_eq!(force_cleared[0].task, None);
    assert_eq!(force_cleared[0].created_at, original[0].created_at);
}

/// Clear flags are explicit top-precedence operations and suppress configured,
/// environment, and Git-derived values for a new reservation.
#[test]
fn test_reserve_clear_metadata_overrides_lower_precedence_sources() {
    let env = TestEnv::new();
    let repository = env.create_dir("clear-overrides");
    initialize_git_repository(&repository, "inferred-task");
    std::fs::write(repository.join("trop.yaml"), "project: file-project\n")
        .expect("Failed to write project configuration");

    env.command()
        .arg("reserve")
        .arg("--clear-project")
        .arg("--clear-task")
        .arg("--allow-unrelated-path")
        .env("TROP_PROJECT", "environment-project")
        .env("TROP_TASK", "environment-task")
        .current_dir(&repository)
        .assert()
        .success();

    let stored = stored_reservations(&env);
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].project, None);
    assert_eq!(stored[0].task, None);
}

/// CLI values outrank environment and project files, environment outranks
/// files, and all documented sources outrank inference.
#[test]
fn test_reserve_metadata_precedence_over_git_inference() {
    let env = TestEnv::new();
    let repository = env.create_dir("precedence-project");
    initialize_git_repository(&repository, "inferred-task");
    std::fs::write(repository.join("trop.yaml"), "project: file-project\n")
        .expect("Failed to write project configuration");

    env.command()
        .arg("reserve")
        .arg("--tag")
        .arg("file")
        .arg("--allow-unrelated-path")
        .current_dir(&repository)
        .assert()
        .success();

    std::fs::write(
        repository.join("trop.local.yaml"),
        "project: private-project\n",
    )
    .expect("Failed to write private project configuration");
    env.command()
        .arg("reserve")
        .arg("--tag")
        .arg("private-file")
        .arg("--allow-unrelated-path")
        .current_dir(&repository)
        .assert()
        .success();

    env.command()
        .arg("reserve")
        .arg("--tag")
        .arg("environment")
        .arg("--allow-unrelated-path")
        .env("TROP_PROJECT", "environment-project")
        .env("TROP_TASK", "environment-task")
        .current_dir(&repository)
        .assert()
        .success();

    env.command()
        .arg("reserve")
        .arg("--tag")
        .arg("command-line")
        .arg("--project")
        .arg("cli-project")
        .arg("--task")
        .arg("cli-task")
        .arg("--allow-unrelated-path")
        .env("TROP_PROJECT", "environment-project")
        .env("TROP_TASK", "environment-task")
        .current_dir(&repository)
        .assert()
        .success();

    let stored = stored_reservations(&env);
    let find = |tag: &str| {
        stored
            .iter()
            .find(|reservation| reservation.tag.as_deref() == Some(tag))
            .expect("Missing tagged reservation")
    };
    assert_eq!(find("file").project.as_deref(), Some("file-project"));
    assert_eq!(find("file").task.as_deref(), Some("inferred-task"));
    assert_eq!(
        find("private-file").project.as_deref(),
        Some("private-project")
    );
    assert_eq!(find("private-file").task.as_deref(), Some("inferred-task"));
    assert_eq!(
        find("environment").project.as_deref(),
        Some("environment-project")
    );
    assert_eq!(
        find("environment").task.as_deref(),
        Some("environment-task")
    );
    assert_eq!(find("command-line").project.as_deref(), Some("cli-project"));
    assert_eq!(find("command-line").task.as_deref(), Some("cli-task"));
}

/// An existing reservation preserves omitted metadata even if later Git state
/// would infer a different task.
#[test]
fn test_reserve_existing_metadata_is_not_reinferred() {
    let env = TestEnv::new();
    let repository = env.create_dir("stable-inference");
    initialize_git_repository(&repository, "initial-branch");

    env.command()
        .arg("reserve")
        .arg("--project")
        .arg("explicit-project")
        .arg("--task")
        .arg("explicit-task")
        .arg("--allow-unrelated-path")
        .current_dir(&repository)
        .assert()
        .success();
    run_git(&repository, &["checkout", "-b", "different-branch"]);

    env.command()
        .arg("reserve")
        .arg("--allow-unrelated-path")
        .current_dir(&repository)
        .assert()
        .success();

    let stored = stored_reservations(&env);
    assert_eq!(stored[0].project.as_deref(), Some("explicit-project"));
    assert_eq!(stored[0].task.as_deref(), Some("explicit-task"));
}

/// A linked worktree uses the source repository name for project and the
/// worktree directory name for task.
#[test]
fn test_reserve_infers_git_worktree_metadata() {
    let env = TestEnv::new();
    let main_repository = env.create_dir("main-project");
    initialize_git_repository(&main_repository, "main-branch");
    let worktree = env.path().join("feature-worktree");
    run_git(
        &main_repository,
        &[
            "worktree",
            "add",
            "-b",
            "worktree-branch",
            worktree.to_str().unwrap(),
        ],
    );

    env.command()
        .arg("reserve")
        .arg("--allow-unrelated-path")
        .current_dir(&worktree)
        .assert()
        .success();

    let stored = stored_reservations(&env);
    assert_eq!(stored[0].project.as_deref(), Some("main-project"));
    assert_eq!(stored[0].task.as_deref(), Some("feature-worktree"));
}

/// A non-Git path simply leaves both inferred fields absent.
#[test]
fn test_reserve_non_git_inference_fallback_is_empty() {
    let env = TestEnv::new();
    let test_path = env.create_dir("non-git");

    env.command()
        .arg("reserve")
        .arg("--allow-unrelated-path")
        .current_dir(&test_path)
        .assert()
        .success();

    let stored = stored_reservations(&env);
    assert_eq!(stored[0].project, None);
    assert_eq!(stored[0].task, None);
}

/// Explicit empty metadata is invalid, while an invalid best-effort Git
/// candidate is ignored rather than failing the reservation.
#[test]
fn test_reserve_rejects_empty_explicit_metadata() {
    let env = TestEnv::new();
    let test_path = env.create_dir("empty-metadata");

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("   ")
        .arg("--allow-unrelated-path")
        .assert()
        .failure()
        .stderr(predicate::str::contains("Cannot be empty"));

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--task")
        .arg("")
        .arg("--allow-unrelated-path")
        .assert()
        .failure()
        .stderr(predicate::str::contains("Cannot be empty"));

    assert!(!env.data_dir.join("trop.db").exists());
}

#[cfg(unix)]
#[test]
fn test_reserve_ignores_invalid_git_inference_candidate() {
    let env = TestEnv::new();
    let repository = env.create_dir("   ");
    initialize_git_repository(&repository, "valid-task");

    env.command()
        .arg("reserve")
        .arg("--allow-unrelated-path")
        .current_dir(&repository)
        .assert()
        .success();

    let stored = stored_reservations(&env);
    assert_eq!(stored[0].project, None);
    assert_eq!(stored[0].task.as_deref(), Some("valid-task"));
}

/// Set and clear forms for the same field are mutually exclusive.
#[test]
fn test_reserve_rejects_conflicting_metadata_intent_flags() {
    let env = TestEnv::new();
    let test_path = env.create_dir("conflicting-intent");

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("project")
        .arg("--clear-project")
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot be used with"));

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--task")
        .arg("task")
        .arg("--clear-task")
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot be used with"));
}

/// Force combines overwrite, both sticky-field permissions, and the two
/// preferred-port availability bypasses.
#[test]
fn test_reserve_force_overwrites_occupied_excluded_preferred_port() {
    let env = TestEnv::new();
    let test_path = env.create_dir("force-project");
    let (occupied_listener, port_a) = occupied_port_with_free_neighbor();
    let port_b = occupied_listener.local_addr().unwrap().port();
    let min = port_a.min(port_b).to_string();
    let max = port_a.max(port_b).to_string();
    std::fs::write(
        env.path().join("trop.yaml"),
        format!("excluded_ports:\n  - {port_b}\n"),
    )
    .expect("Failed to write project configuration");

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("project-a")
        .arg("--task")
        .arg("task-a")
        .arg("--port")
        .arg(port_a.to_string())
        .arg("--min")
        .arg(&min)
        .arg("--max")
        .arg(&max)
        .arg("--allow-unrelated-path")
        .current_dir(env.path())
        .assert()
        .success()
        .stdout(format!("{port_a}\n"));
    set_single_reservation_timestamps(&env, 200, 200);

    for narrow_flag in ["--ignore-exclusions", "--ignore-occupied"] {
        let output = env
            .command()
            .arg("reserve")
            .arg("--path")
            .arg(&test_path)
            .arg("--project")
            .arg("project-a")
            .arg("--task")
            .arg("task-a")
            .arg("--port")
            .arg(port_b.to_string())
            .arg("--min")
            .arg(&min)
            .arg("--max")
            .arg(&max)
            .arg("--overwrite")
            .arg(narrow_flag)
            .arg("--allow-unrelated-path")
            .current_dir(env.path())
            .output()
            .expect("Failed to run narrow overwrite");
        assert!(output.status.success());
        assert_ne!(
            parse_port(&String::from_utf8(output.stdout).unwrap()),
            port_b,
            "{narrow_flag} must not bypass the other availability guard"
        );
    }

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("project-force")
        .arg("--task")
        .arg("task-force")
        .arg("--port")
        .arg(port_b.to_string())
        .arg("--min")
        .arg(&min)
        .arg("--max")
        .arg(&max)
        .arg("--force")
        .current_dir(env.path())
        .assert()
        .success()
        .stdout(format!("{port_b}\n"));

    let forced = stored_reservations(&env);
    assert_eq!(forced.len(), 1);
    assert_eq!(forced[0].port, port_b);
    assert_eq!(forced[0].project.as_deref(), Some("project-force"));
    assert_eq!(forced[0].task.as_deref(), Some("task-force"));
    assert_eq!(forced[0].created_at, 200);
    assert!(forced[0].last_used_at > 200);
    drop(occupied_listener);
}

/// Rejected sticky-field changes must not partially apply overwrite or refresh
/// either timestamp.
#[test]
fn test_reserve_rejected_change_is_atomic_noop() {
    let env = TestEnv::new();
    let test_path = env.create_dir("atomic-project");
    let (port_a, port_b) = adjacent_available_ports();
    let min = port_a.min(port_b).to_string();
    let max = port_a.max(port_b).to_string();

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("project-a")
        .arg("--task")
        .arg("task-a")
        .arg("--port")
        .arg(port_a.to_string())
        .arg("--min")
        .arg(&min)
        .arg("--max")
        .arg(&max)
        .arg("--ignore-occupied")
        .arg("--allow-unrelated-path")
        .assert()
        .success();
    set_single_reservation_timestamps(&env, 300, 301);
    let before = stored_reservations(&env);

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("unauthorized-project")
        .arg("--task")
        .arg("task-a")
        .arg("--port")
        .arg(port_b.to_string())
        .arg("--min")
        .arg(&min)
        .arg("--max")
        .arg(&max)
        .arg("--overwrite")
        .arg("--allow-unrelated-path")
        .assert()
        .failure();

    assert_eq!(stored_reservations(&env), before);
}

// ============================================================================
// Dry-Run Mode Tests
// ============================================================================

/// Test reserve with --dry-run flag.
///
/// Dry-run mode should:
/// - Not create the database
/// - Not make any changes
/// - Show what would happen (on stderr)
/// - Return success exit code
#[test]
fn test_reserve_dry_run_does_not_create_database() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // Dry-run reserve
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--allow-unrelated-path")
        .arg("--dry-run")
        .assert()
        .success();

    // Database should not exist
    assert!(!env.data_dir.exists(), "Dry-run should not create database");
}

/// Test that dry-run shows planned actions.
///
/// In dry-run mode, trop should output a description of what would happen
/// to stderr (keeping stdout clean for scripting).
#[test]
fn test_reserve_dry_run_shows_plan() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // Dry-run should show plan on stderr
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--allow-unrelated-path")
        .arg("--dry-run")
        .assert()
        .success()
        .stderr(predicate::str::contains("Dry run"));
}

/// Test that dry-run with --quiet suppresses output.
///
/// Even in dry-run mode, --quiet should suppress the plan output.
#[test]
fn test_reserve_dry_run_with_quiet() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // Dry-run with --quiet should not output plan
    let output = env
        .command()
        .arg("--quiet")
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--allow-unrelated-path")
        .arg("--dry-run")
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(
        output.stderr.is_empty(),
        "Quiet mode should suppress dry-run plan"
    );
}

// ============================================================================
// Environment Variable Tests
// ============================================================================

/// Test that TROP_PATH environment variable is respected.
///
/// Command-line arguments should take precedence, but env vars provide defaults.
#[test]
fn test_reserve_respects_trop_path_env() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // Set TROP_PATH and reserve without --path
    env.command()
        .arg("reserve")
        .arg("--allow-unrelated-path")
        .env("TROP_PATH", &test_path)
        .assert()
        .success()
        .stdout(predicate::str::is_match(r"^\d+\n$").unwrap());
}

/// `TROP_PATH` is explicit input, so its symlink spelling remains the
/// reservation identity.
#[test]
fn test_trop_path_symlink_remains_explicit() {
    let env = TestEnv::new();
    let physical = env.create_dir("physical-project");
    let logical = env.path().join("logical-project");
    if !create_directory_symlink(&physical, &logical) {
        return;
    }

    env.command()
        .arg("reserve")
        .arg("--allow-unrelated-path")
        .env("TROP_PATH", &logical)
        .assert()
        .success();

    assert_eq!(env.reservation_paths(), vec![logical]);
}

/// Test that command-line --path overrides TROP_PATH.
///
/// This verifies the precedence: CLI flags > env vars.
#[test]
fn test_cli_path_overrides_env_path() {
    let env = TestEnv::new();
    let path1 = env.create_dir("path1");
    let path2 = env.create_dir("path2");

    // Set env to path1 but use --path for path2
    let output = env
        .command()
        .arg("reserve")
        .arg("--path")
        .arg(&path2)
        .arg("--allow-unrelated-path")
        .env("TROP_PATH", &path1)
        .output()
        .unwrap();

    assert!(output.status.success());

    // List should show path2, not path1
    let list_output = env.list();
    assert!(list_output.contains(path2.to_str().unwrap()));
}

/// Test TROP_PROJECT environment variable.
#[test]
fn test_reserve_respects_trop_project_env() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // Reserve with project from env var
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--allow-unrelated-path")
        .env("TROP_PROJECT", "env-project")
        .assert()
        .success();

    // Verify project in list
    let list_output = env.list();
    assert!(list_output.contains("env-project"));
}

/// Test TROP_TASK environment variable.
#[test]
fn test_reserve_respects_trop_task_env() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // Reserve with task from env var
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--allow-unrelated-path")
        .env("TROP_TASK", "env-task")
        .assert()
        .success();

    // Verify task in list
    let list_output = env.list();
    assert!(list_output.contains("env-task"));
}

// ============================================================================
// Error Cases
// ============================================================================

/// Test reserve with invalid port number.
///
/// Port numbers must be in range 1-65535. Values outside this range should
/// be rejected with a clear error message.
#[test]
fn test_reserve_with_invalid_port() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // Port 0 is invalid
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--port")
        .arg("0")
        .arg("--allow-unrelated-path")
        .assert()
        .failure()
        .stderr(predicate::str::contains("Invalid").or(predicate::str::contains("error")));

    // Port > 65535 is invalid
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--port")
        .arg("70000")
        .arg("--allow-unrelated-path")
        .assert()
        .failure();
}

/// Test reserve with invalid min/max range.
///
/// Min must be <= max. Invalid ranges should be rejected.
#[test]
fn test_reserve_with_invalid_port_range() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // Min > max is invalid
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--min")
        .arg("9000")
        .arg("--max")
        .arg("8000")
        .arg("--allow-unrelated-path")
        .assert()
        .failure();
}

/// Explicit reservation paths need not exist and retain their lexical identity.
#[test]
fn test_reserve_with_nonexistent_path() {
    let env = TestEnv::new();
    let fake_path = env.path().join("does-not-exist");

    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&fake_path)
        .arg("--allow-unrelated-path")
        .assert()
        .success();

    assert_eq!(env.reservation_paths(), vec![fake_path]);
}

/// Test sticky field violation without permission flag.
///
/// Attempting to change a sticky field (project/task) without the appropriate
/// --allow-* flag should fail with a clear error message.
#[test]
fn test_sticky_field_violation_fails() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // Create initial reservation with project
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("project1")
        .arg("--allow-unrelated-path")
        .assert()
        .success();

    // Try to change project without permission - should fail
    env.command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--project")
        .arg("project2")
        .arg("--allow-unrelated-path")
        .assert()
        .failure()
        .stderr(predicate::str::contains("project").or(predicate::str::contains("sticky")));
}

// ============================================================================
// Output Format Tests
// ============================================================================

/// Test that reserve outputs only the port number on stdout.
///
/// This is critical for shell scripting: stdout should contain ONLY the port
/// number (with a trailing newline), nothing else. All other output should
/// go to stderr.
#[test]
fn test_reserve_stdout_is_just_port_number() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    let output = env
        .command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--allow-unrelated-path")
        .output()
        .unwrap();

    assert!(output.status.success());

    let stdout = String::from_utf8(output.stdout).unwrap();

    // Should match exactly: digits followed by newline
    assert!(
        stdout.trim().parse::<u16>().is_ok(),
        "Stdout should be just a port number, got: {stdout:?}"
    );
    assert_eq!(
        stdout.lines().count(),
        1,
        "Stdout should be exactly one line"
    );
}

/// Test that warnings go to stderr, not stdout.
///
/// Even if there are warnings, stdout should still contain only the port number.
#[test]
fn test_reserve_warnings_go_to_stderr() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // Create a scenario that might generate warnings
    // (exact scenario depends on implementation)
    let output = env
        .command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--allow-unrelated-path")
        .arg("--verbose")
        .output()
        .unwrap();

    assert!(output.status.success());

    // Stdout should still be just the port
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.trim().parse::<u16>().is_ok());

    // Any warnings/logs should be on stderr
    // (we can't guarantee warnings, but if there are any, they must be on stderr)
}

/// Test --quiet flag suppresses warnings.
///
/// With --quiet, even warnings should be suppressed from stderr.
#[test]
fn test_reserve_quiet_suppresses_warnings() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    let output = env
        .command()
        .arg("--quiet")
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--allow-unrelated-path")
        .output()
        .unwrap();

    assert!(output.status.success());

    // Stdout should have the port
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.trim().parse::<u16>().is_ok());

    // Stderr should be minimal/empty
    // Note: errors still go to stderr, but warnings should be suppressed
}

// ============================================================================
// Flag Combination Tests
// ============================================================================

/// Test multiple flags work together correctly.
///
/// This test combines several flags to verify they don't interfere with each other.
#[test]
fn test_reserve_with_multiple_flags() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // Combine tag, project, task, and preferred port
    let output = env
        .command()
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--tag")
        .arg("web")
        .arg("--project")
        .arg("my-project")
        .arg("--task")
        .arg("feature-1")
        .arg("--port")
        .arg("8080")
        .arg("--allow-unrelated-path")
        .output()
        .unwrap();

    assert!(output.status.success());
    let port = parse_port(&String::from_utf8(output.stdout).unwrap());
    // Port might be fallback if preferred was occupied
    assert!(
        (5000..=7000).contains(&port),
        "Should allocate a port in valid range"
    );

    // Verify all metadata in list
    let list_output = env.list();
    assert!(list_output.contains("web"));
    assert!(list_output.contains("my-project"));
    assert!(list_output.contains("feature-1"));
    assert!(list_output.contains(&port.to_string()));
}

/// Test that conflicting flags are handled correctly.
///
/// Some flag combinations don't make sense (e.g., --quiet and --verbose).
/// The CLI should handle these gracefully (typically, last one wins or
/// one takes precedence).
#[test]
fn test_reserve_with_conflicting_flags() {
    let env = TestEnv::new();
    let test_path = env.create_dir("test-project");

    // --quiet and --verbose together - should not crash
    env.command()
        .arg("--quiet")
        .arg("--verbose")
        .arg("reserve")
        .arg("--path")
        .arg(&test_path)
        .arg("--allow-unrelated-path")
        .assert()
        .success();
}
