//! Checks on real apps and processes that they end up in the right group.

mod common;

use common::Helper;
use culprit_core::groups::{AppId, Group, Groups};
use culprit_core::process::Scan;
use culprit_core::sessions::Sessions;
use culprit_macos::apps::bundle_id;
use culprit_macos::process::scan;
use std::path::Path;
use std::process::{self, Command};
use std::time::Duration;
use std::{env, fs, thread};

#[test]
#[ignore = "only runs as the app in the test below"]
fn stand_in_app() {
    if env::var_os("STAND_IN_APP").is_some() {
        thread::sleep(Duration::from_secs(20));
    }
}

/// This test program, running from inside an app folder.
fn start_app(folder: &Path, info: Option<&str>) -> Helper {
    let programs = folder.join("Contents/MacOS");
    fs::create_dir_all(&programs).unwrap();
    if let Some(info) = info {
        fs::write(folder.join("Contents/Info.plist"), info).unwrap();
    }
    let program = programs.join("app");
    fs::copy(env::current_exe().unwrap(), &program).unwrap();
    Helper::start(
        Command::new(&program)
            .args(["--exact", "stand_in_app", "--ignored"])
            .env("STAND_IN_APP", "1"),
    )
}

#[test]
fn reads_the_bundle_ids_of_real_apps() {
    let safari = "/System/Volumes/Preboot/Cryptexes/App/System/Applications/Safari.app";
    let notes = "/System/Applications/Notes.app";
    assert_eq!(bundle_id(notes).as_deref(), Some("com.apple.Notes"));
    assert_eq!(bundle_id(safari).as_deref(), Some("com.apple.Safari"));
    assert_eq!(bundle_id("/System/Applications"), None);
    assert_eq!(bundle_id("/no/such/Thing.app"), None);
    assert_eq!(bundle_id(""), None);
}

#[test]
fn real_processes_get_the_right_group() {
    let folder = env::temp_dir().join(format!("culprit-groups-{}", process::id()));
    fs::create_dir_all(&folder).unwrap();
    // macOS reports the real path, without links.
    let folder = folder.canonicalize().unwrap();
    let with_id = folder.join("With ID.app");
    let without_id = folder.join("Without ID.app");
    let info = r#"<plist version="1.0"><dict>
        <key>CFBundleIdentifier</key><string>com.example.stand-in</string>
        </dict></plist>"#;
    let mut first = start_app(&with_id, Some(info));
    let second = start_app(&without_id, None);
    let alone = Helper::start(Command::new("sleep").arg("20"));
    let ours = [&first, &second, &alone].map(|helper| helper.child.id() as i32);

    // Without anything in between, because the tests may be running inside a real agent.
    let scan_ours = || -> Scan {
        let mut scan = scan().unwrap();
        scan.processes
            .retain(|p| p.id.pid <= 1 || ours.contains(&p.id.pid));
        scan
    };
    let (mut sessions, mut groups) = (Sessions::new(), Groups::new());
    let mut groups_in = |scan: &Scan| {
        sessions = sessions.advance(scan);
        let (next, found) = groups.advance(scan, &sessions, &bundle_id);
        groups = next;
        let group_of = |pid| {
            let process = scan.processes.iter().find(|p| p.id.pid == pid).unwrap();
            found[&process.id].clone()
        };
        assert_eq!([0, 1].map(group_of), [Group::System, Group::System]);
        ours.map(group_of)
    };

    let running = scan_ours();
    let sleep = running.processes.iter().find(|p| p.id.pid == ours[2]);
    let without_id = without_id.to_str().unwrap();
    let expected = [
        Group::App(AppId::Bundle("com.example.stand-in".into())),
        Group::App(AppId::Folder(without_id.into())),
        Group::Single(sleep.unwrap().id),
    ];
    assert_eq!(groups_in(&running), expected);

    // Not collected, so it stays a zombie and loses its path.
    first.child.kill().unwrap();
    let is_zombie = |scan: &Scan| {
        let app = scan.processes.iter().find(|p| p.id.pid == ours[0]);
        app.is_some_and(|p| p.zombie && p.path.is_none())
    };
    let after = (0..100).find_map(|_| {
        thread::sleep(Duration::from_millis(20));
        Some(scan_ours()).filter(is_zombie)
    });
    assert_eq!(groups_in(&after.expect("it should be a zombie")), expected);
    fs::remove_dir_all(&folder).unwrap();
}
