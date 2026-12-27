use crate::clock::{Gap, Timestamp, gap};
use crate::heap_size::HeapSize;
use crate::process::{ProcessId, ProcessSample, Scan};
use crate::sessions::{Session, Sessions};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Programs in here are part of macOS. `/bin` and `/usr/bin` aren't listed, because people run
/// those themselves.
const SYSTEM_FOLDERS: [&str; 5] = [
    "/System/Library",
    "/usr/libexec",
    "/usr/sbin",
    "/Library/Apple",
    "/sbin",
];

/// macOS keeps Safari and WebKit in separate volumes, laid out like the main one.
const CRYPTEXES: [&str; 4] = [
    "/System/Volumes/Preboot/Cryptexes/OS",
    "/System/Volumes/Preboot/Cryptexes/App",
    "/System/Cryptexes/OS",
    "/System/Cryptexes/App",
];

/// kernel_task, which never has a path.
const KERNEL_PID: i32 = 0;

/// The workload a process is counted under. Processes with equal groups are reported together.
///
/// This is only for summaries. Each process keeps its own measurements, so a single system
/// process can still be named.
///
/// The order means nothing. It's there so that ties are always settled the same way.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Group {
    Session(Session),
    App(AppId),
    System,
    Single(ProcessId),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AppId {
    /// Such as `com.apple.Notes`. Two copies of an app share it.
    Bundle(Arc<str>),
    /// The app's folder, if it has no bundle ID. The full path, because unrelated apps can
    /// have the same name.
    Folder(Arc<str>),
}

/// The group of every process in a scan.
pub type ProcessGroups = HashMap<ProcessId, Group>;

impl Group {
    /// The only part of a group that takes memory of its own.
    pub(crate) fn text(&self) -> Option<&str> {
        match self {
            Self::App(AppId::Bundle(text) | AppId::Folder(text)) => Some(text),
            Self::Session(_) | Self::System | Self::Single(_) => None,
        }
    }

    /// A copy with its own text, so whoever keeps it can count exactly what it uses.
    pub(crate) fn unshared(&self) -> Self {
        match self {
            Self::App(AppId::Bundle(id)) => Self::App(AppId::Bundle((**id).into())),
            Self::App(AppId::Folder(path)) => Self::App(AppId::Folder((**path).into())),
            Self::Session(_) | Self::System | Self::Single(_) => self.clone(),
        }
    }
}

/// Remembers which group each process belongs to, so a group doesn't change when macOS stops
/// telling us a path, as it does for zombies.
///
/// It holds at most the processes of the last two scans, and the apps they belong to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Groups {
    last_scan: Option<Timestamp>,
    /// By PID. An entry goes away as soon as its PID belongs to another process.
    known: HashMap<i32, Known>,
    /// By folder. Kept while the app runs, so its group can't change halfway.
    apps: HashMap<Arc<str>, AppId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Known {
    id: ProcessId,
    group: Group,
    /// Only for `Group::App`.
    app_folder: Option<Arc<str>>,
    /// The last scan didn't have it.
    missing: bool,
}

impl Groups {
    pub fn new() -> Self {
        Self::default()
    }

    /// Works out the groups in the next scan, and what to remember after it. Like
    /// `Sessions::advance`, it leaves this one alone in case the scan gets rejected.
    ///
    /// `sessions` has to include this scan already. `bundle_id` reads the ID of the app in a
    /// folder.
    #[must_use]
    pub fn advance(
        &self,
        scan: &Scan,
        sessions: &Sessions,
        bundle_id: &dyn Fn(&str) -> Option<String>,
    ) -> (Self, ProcessGroups) {
        let gap = self.last_scan.as_ref().map(|last| gap(last, &scan.time));
        if !matches!(gap, None | Some(Gap::Awake { .. } | Gap::Slept { .. })) {
            return Self::new().advance(scan, sessions, bundle_id);
        }

        let present = scan.processes.iter().map(|process| process.id.pid);
        let exited = scan.exited_during.iter().map(|id| id.pid);
        let listed: HashSet<i32> = present.chain(exited).collect();

        // Anything missing for the second time in a row is left out.
        let missing: Vec<_> = self
            .known
            .values()
            .filter(|known| !known.missing && !listed.contains(&known.id.pid))
            .collect();
        let mut known = HashMap::with_capacity(scan.processes.len() + missing.len());
        for process in missing {
            let missing = Known {
                missing: true,
                ..process.clone()
            };
            known.insert(process.id.pid, missing);
        }

        let mut apps = self.apps.clone();
        let mut groups = ProcessGroups::with_capacity(scan.processes.len());
        for process in &scan.processes {
            let id = process.id;
            let session = sessions.session_of(id);
            let (group, app_folder) = self.group_of(process, session, &mut apps, bundle_id);
            groups.insert(id, group.clone());
            let now = Known {
                id,
                group,
                app_folder,
                missing: false,
            };
            known.insert(id.pid, now);
        }

        let in_use: HashSet<_> = known
            .values()
            .filter_map(|known| known.app_folder.as_ref())
            .collect();
        let apps = apps
            .into_iter()
            .filter(|(folder, _)| in_use.contains(folder))
            .collect();
        let next = Self {
            last_scan: Some(scan.time.clone()),
            known,
            apps,
        };
        (next, groups)
    }

    /// How much memory this keeps, where `allocated_size` is the same as for the ring.
    pub fn retained_bytes(&self, allocated_size: fn(usize) -> usize) -> usize {
        let heap_size = HeapSize::new(allocated_size);
        let boot_id = self.last_scan.as_ref().and_then(|t| t.boot_id.as_deref());
        // Processes share all of their text with these.
        let text = self.apps.iter().map(|(folder, app)| {
            let bundle_id = match app {
                AppId::Bundle(id) => heap_size.shared_text(id),
                // The same text as `folder`.
                AppId::Folder(_) => 0,
            };
            heap_size.shared_text(folder) + bundle_id
        });
        size_of::<Self>()
            + heap_size.map::<i32, Known>(self.known.capacity())
            + heap_size.map::<Arc<str>, AppId>(self.apps.capacity())
            + text.sum::<usize>()
            + heap_size.text(boot_id.unwrap_or(""))
    }

    /// Finds a process's group, and its app folder if that's what decided it.
    fn group_of(
        &self,
        process: &ProcessSample,
        session: Option<Session>,
        apps: &mut HashMap<Arc<str>, AppId>,
        bundle_id: &dyn Fn(&str) -> Option<String>,
    ) -> (Group, Option<Arc<str>>) {
        let id = process.id;
        if let Some(session) = session {
            return (Group::Session(session), None);
        }
        if id.pid == KERNEL_PID {
            return (Group::System, None);
        }
        let Some(path) = process.path.as_deref() else {
            let before = self.known.get(&id.pid).filter(|before| before.id == id);
            return match before {
                Some(before) => (before.group.clone(), before.app_folder.clone()),
                None => (Group::Single(id), None),
            };
        };
        if is_system(path) {
            return (Group::System, None);
        }
        let Some(folder) = app_folder(path) else {
            return (Group::Single(id), None);
        };

        let place = without_cryptex(folder);
        if let Some((place, app)) = apps.get_key_value(place) {
            return (Group::App(app.clone()), Some(place.clone()));
        }
        let place: Arc<str> = place.into();
        let app = match bundle_id(folder).filter(|bundle_id| !bundle_id.is_empty()) {
            Some(bundle_id) => AppId::Bundle(bundle_id.into()),
            None => AppId::Folder(place.clone()),
        };
        apps.insert(place.clone(), app.clone());
        (Group::App(app), Some(place))
    }
}

/// The part of `path` after `folder`, if it's inside it.
fn inside<'a>(path: &'a str, folder: &str) -> Option<&'a str> {
    // Without the slash, `/usr/sbin-tools` would count as inside `/usr/sbin`.
    path.strip_prefix(folder)
        .filter(|rest| rest.starts_with('/'))
}

fn without_cryptex(path: &str) -> &str {
    CRYPTEXES
        .iter()
        .find_map(|cryptex| inside(path, cryptex))
        .unwrap_or(path)
}

fn is_system(path: &str) -> bool {
    let path = without_cryptex(path);
    SYSTEM_FOLDERS
        .iter()
        .any(|folder| inside(path, folder).is_some())
}

/// The outermost `.app` folder a program is in. Helpers often have an app folder of their own
/// inside the main one.
fn app_folder(path: &str) -> Option<&str> {
    path.match_indices(".app/")
        .map(|(start, _)| &path[..start + ".app".len()])
        .find(|folder| !folder.ends_with("/.app"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::LedgerState;
    use crate::process::{Reading, Source};
    use std::cell::RefCell;
    use std::num::NonZeroU32;
    use std::time::{Duration, SystemTime};

    const SLACK: &str = "/Applications/Slack.app/Contents/MacOS/Slack";
    const NODE: &str = "/opt/homebrew/bin/node";

    fn process(path: &str, pid: i32) -> ProcessSample {
        ProcessSample {
            id: ProcessId {
                pid,
                started_at_us: pid as u64,
            },
            started_awake_ns: None,
            parent_pid: 1,
            user_id: 501,
            name: "test".to_string(),
            path: Some(path.to_string()),
            zombie: false,
            footprint: None,
            cpu_ns: None,
            children_cpu_ns: None,
            scheduling: None,
        }
    }

    fn without_path(process: ProcessSample) -> ProcessSample {
        ProcessSample {
            path: None,
            ..process
        }
    }

    fn bundle(id: &str) -> Group {
        Group::App(AppId::Bundle(id.into()))
    }

    fn folder(path: &str) -> Group {
        Group::App(AppId::Folder(path.into()))
    }

    /// Feeds in scans that are 2 s apart.
    struct Feed {
        sessions: Sessions,
        groups: Groups,
        time: Timestamp,
        /// The apps on this pretend Mac, by folder.
        bundle_ids: HashMap<String, String>,
        /// Every folder we were asked about.
        asked: RefCell<Vec<String>>,
    }

    impl Feed {
        fn new(bundle_ids: &[(&str, &str)]) -> Self {
            let bundle_ids = bundle_ids.iter();
            Self {
                sessions: Sessions::new(),
                groups: Groups::new(),
                time: Timestamp {
                    awake_ns: 0,
                    total_ns: 0,
                    wall: SystemTime::UNIX_EPOCH,
                    boot_id: Some("first boot".to_string()),
                },
                bundle_ids: bundle_ids
                    .map(|(folder, id)| (folder.to_string(), id.to_string()))
                    .collect(),
                asked: RefCell::default(),
            }
        }

        fn with_slack() -> Self {
            Self::new(&[("/Applications/Slack.app", "com.slack")])
        }

        /// The groups, in the same order as the processes.
        fn scan(&mut self, processes: &[ProcessSample]) -> Vec<Group> {
            self.scan_with_exits(processes, &[])
        }

        fn scan_with_exits(
            &mut self,
            processes: &[ProcessSample],
            exited_during: &[ProcessId],
        ) -> Vec<Group> {
            self.time.awake_ns += 2_000_000_000;
            self.time.total_ns += 2_000_000_000;
            let scan = Scan {
                time: self.time.clone(),
                took: Duration::from_millis(5),
                core_count: NonZeroU32::new(8).unwrap(),
                processes: processes.to_vec(),
                exited_during: exited_during.to_vec(),
                ledger: LedgerState::default(),
            };
            self.sessions = self.sessions.advance(&scan);
            let (next, groups) = self.groups.advance(&scan, &self.sessions, &|folder| {
                self.asked.borrow_mut().push(folder.to_string());
                self.bundle_ids.get(folder).cloned()
            });
            self.groups = next;
            assert_eq!(groups.len(), processes.len());
            processes.iter().map(|p| groups[&p.id].clone()).collect()
        }

        fn group_at(&mut self, path: &str) -> Group {
            self.scan(&[process(path, 900)]).remove(0)
        }
    }

    #[test]
    fn a_session_comes_before_everything_else() {
        let agent = process("/opt/homebrew/bin/codex", 60);
        let from_agent = |path, pid| ProcessSample {
            parent_pid: 60,
            ..process(path, pid)
        };
        let mut feed = Feed::with_slack();
        let groups = feed.scan(&[
            agent.clone(),
            from_agent(SLACK, 70),
            from_agent("/usr/libexec/helper", 71),
            from_agent(NODE, 72),
            process(SLACK, 73),
        ]);

        let Group::Session(session) = &groups[0] else {
            panic!("{:?} isn't a session", groups[0]);
        };
        assert_eq!(session.root, agent.id);
        assert_eq!(session.agent.name(), "codex");
        assert!(groups[..4].iter().all(|group| *group == groups[0]));
        assert_eq!(groups[4], bundle("com.slack"));

        // The agent is long gone, but what it started still belongs to it.
        let left = ProcessSample {
            parent_pid: 1,
            ..from_agent(SLACK, 70)
        };
        for _ in 0..5 {
            assert_eq!(feed.scan(std::slice::from_ref(&left)), groups[..1]);
        }
    }

    #[test]
    fn an_app_is_the_outermost_app_folder() {
        let mut feed = Feed::new(&[
            ("/Applications/Slack.app", "com.slack"),
            (
                "/Applications/Slack.app/Contents/Frameworks/Helper.app",
                "com.slack.helper",
            ),
        ]);
        let helper = "/Applications/Slack.app/Contents/Frameworks/Helper.app/Contents/MacOS/Helper";
        assert_eq!(feed.group_at(SLACK), bundle("com.slack"));
        assert_eq!(feed.group_at(helper), bundle("com.slack"));
    }

    #[test]
    fn only_a_folder_ending_in_app_is_an_app() {
        for path in [
            "/Users/me/.app/bin/server",
            "/Users/me/build/tool.app",
            "/Users/me/my.apps/server",
            "/Users/me/tool.app-backup/server",
        ] {
            let alone = Group::Single(process(path, 900).id);
            assert_eq!(Feed::new(&[]).group_at(path), alone, "{path}");
        }
        let nested = Feed::new(&[]).group_at("/Users/me/.app/Real.app/Contents/MacOS/Real");
        assert_eq!(nested, folder("/Users/me/.app/Real.app"));
    }

    #[test]
    fn what_an_app_starts_is_not_part_of_it() {
        let terminal = process("/Applications/Terminal.app/Contents/MacOS/Terminal", 50);
        let build = ProcessSample {
            parent_pid: 50,
            ..process(NODE, 60)
        };
        let groups = Feed::new(&[]).scan(&[terminal, build.clone()]);
        assert_eq!(groups[1], Group::Single(build.id));
    }

    #[test]
    fn copies_of_an_app_are_grouped_by_bundle_id() {
        let moved = "/private/var/folders/x/AppTranslocation/1/d/Slack.app";
        let mut feed = Feed::new(&[
            ("/Applications/Slack.app", "com.slack"),
            (moved, "com.slack"),
        ]);
        let groups = feed.scan(&[
            process(SLACK, 60),
            process(&format!("{moved}/Contents/MacOS/Slack"), 70),
        ]);
        assert_eq!(groups, [bundle("com.slack"), bundle("com.slack")]);
    }

    #[test]
    fn apps_without_a_bundle_id_are_told_apart_by_folder() {
        let first = "/Users/me/one/Helper.app";
        let second = "/Users/me/two/Helper.app";
        // An empty ID is no better than none.
        let mut feed = Feed::new(&[(second, "")]);
        let groups = feed.scan(&[
            process(&format!("{first}/Contents/MacOS/Helper"), 60),
            process(&format!("{first}/Contents/MacOS/Other"), 61),
            process(&format!("{second}/Contents/MacOS/Helper"), 70),
        ]);
        assert_eq!(groups, [folder(first), folder(first), folder(second)]);

        // A bundle ID that looks like a folder is still something else.
        let odd = Feed::new(&[(second, first)]).group_at(&format!("{second}/Contents/MacOS/x"));
        assert_ne!(odd, folder(first));
    }

    #[test]
    fn macos_itself_is_the_system() {
        for path in [
            "/System/Library/CoreServices/Finder.app/Contents/MacOS/Finder",
            "/System/Library/PrivateFrameworks/SkyLight.framework/Resources/WindowServer",
            "/usr/libexec/logd",
            "/usr/sbin/cfprefsd",
            "/Library/Apple/System/Library/CoreServices/XProtect.app/Contents/MacOS/XProtect",
            "/sbin/launchd",
        ] {
            assert_eq!(Feed::new(&[]).group_at(path), Group::System, "{path}");
        }
        let kernel_task = without_path(process("", 0));
        assert_eq!(Feed::new(&[]).scan(&[kernel_task]), [Group::System]);
    }

    #[test]
    fn similar_folders_are_not_the_system() {
        for path in [
            "/usr/sbin-tools/server",
            "/System/Library2/server",
            "/Users/me/usr/sbin/server",
            "/usr/bin/python3",
            "/bin/zsh",
            "/usr/local/bin/node",
            NODE,
        ] {
            let alone = Group::Single(process(path, 900).id);
            assert_eq!(Feed::new(&[]).group_at(path), alone, "{path}");
        }
    }

    #[test]
    fn apps_that_come_with_macos_are_still_apps() {
        let notes = "/System/Applications/Notes.app";
        let mut feed = Feed::new(&[(notes, "com.apple.Notes")]);
        let group = feed.group_at(&format!("{notes}/Contents/MacOS/Notes"));
        assert_eq!(group, bundle("com.apple.Notes"));
    }

    #[test]
    fn known_cryptexes_are_looked_through() {
        let safari = "/System/Applications/Safari.app";
        for cryptex in [
            "/System/Volumes/Preboot/Cryptexes/OS",
            "/System/Volumes/Preboot/Cryptexes/App",
            "/System/Cryptexes/OS",
            "/System/Cryptexes/App",
        ] {
            let program = format!("{cryptex}{safari}/Contents/MacOS/Safari");
            let on_disk = format!("{cryptex}{safari}");
            // It has to be read from where it really is.
            let mut feed = Feed::new(&[(&on_disk, "com.apple.Safari")]);
            assert_eq!(feed.group_at(&program), bundle("com.apple.Safari"));
            assert_eq!(Feed::new(&[]).group_at(&program), folder(safari));

            let webkit = format!("{cryptex}/System/Library/Frameworks/WebKit.framework/WebContent");
            assert_eq!(Feed::new(&[]).group_at(&webkit), Group::System);
        }
    }

    #[test]
    fn other_cryptex_names_are_left_alone() {
        for cryptex in [
            "/System/Volumes/Preboot/Cryptexes/Incoming",
            "/System/Volumes/Preboot/Cryptexes/OSX",
            "/System/Cryptexes/Apple",
        ] {
            let tool = format!("{cryptex}/usr/libexec/tool");
            let alone = Group::Single(process(&tool, 900).id);
            assert_eq!(Feed::new(&[]).group_at(&tool), alone);

            let app = format!("{cryptex}/Applications/Tool.app");
            let program = format!("{app}/Contents/MacOS/Tool");
            assert_eq!(Feed::new(&[]).group_at(&program), folder(&app));
        }
    }

    #[test]
    fn losing_a_path_or_reading_never_changes_a_group() {
        let reading = Some(Reading {
            value: 5,
            source: Source::PidRusage,
        });
        let paths = [SLACK, "/usr/libexec/logd", NODE];
        let processes: Vec<_> = (60..)
            .zip(paths)
            .map(|(pid, path)| ProcessSample {
                footprint: reading,
                cpu_ns: reading,
                children_cpu_ns: reading,
                scheduling: None,
                ..process(path, pid)
            })
            .collect();
        let mut unreadable = processes.clone();
        for process in &mut unreadable {
            process.footprint = None;
            process.cpu_ns = None;
            process.children_cpu_ns = None;
        }
        let mut zombies = unreadable.clone();
        for process in &mut zombies {
            process.path = None;
            process.zombie = true;
        }

        let mut feed = Feed::with_slack();
        let expected = [
            bundle("com.slack"),
            Group::System,
            Group::Single(processes[2].id),
        ];
        assert_eq!(feed.scan(&processes), expected);
        assert_eq!(feed.scan(&unreadable), expected);
        for _ in 0..5 {
            assert_eq!(feed.scan(&zombies), expected);
        }
        assert_eq!(feed.scan(&processes), expected);
        // The zombie kept its app remembered all along.
        assert_eq!(feed.asked.borrow().len(), 1);
    }

    #[test]
    fn a_new_program_changes_the_group() {
        let mut feed = Feed::with_slack();
        let alone = Group::Single(process(NODE, 900).id);
        assert_eq!(feed.scan(&[without_path(process(NODE, 900))])[0], alone);
        assert_eq!(feed.group_at(SLACK), bundle("com.slack"));
        assert_eq!(feed.group_at("/usr/libexec/logd"), Group::System);
        assert_eq!(feed.group_at(NODE), alone);
    }

    #[test]
    fn one_missed_scan_keeps_the_group_but_two_do_not() {
        let zombie = without_path(process(SLACK, 60));
        for (scans_missed, expected) in [(1, bundle("com.slack")), (2, Group::Single(zombie.id))] {
            let mut feed = Feed::with_slack();
            feed.scan(&[process(SLACK, 60)]);
            for _ in 0..scans_missed {
                feed.scan(&[]);
            }
            assert_eq!(feed.scan(std::slice::from_ref(&zombie)), [expected]);
        }

        // Only misses in a row count.
        let mut feed = Feed::with_slack();
        feed.scan(&[process(SLACK, 60)]);
        for _ in 0..3 {
            feed.scan(&[]);
            assert_eq!(
                feed.scan(std::slice::from_ref(&zombie)),
                [bundle("com.slack")]
            );
        }
    }

    #[test]
    fn a_reused_pid_never_inherits_a_group() {
        let other = ProcessSample {
            id: ProcessId {
                pid: 60,
                started_at_us: 5_000,
            },
            ..without_path(process(SLACK, 60))
        };
        let mut feed = Feed::with_slack();
        feed.scan(&[process(SLACK, 60)]);
        assert_eq!(
            feed.scan(std::slice::from_ref(&other)),
            [Group::Single(other.id)]
        );
    }

    #[test]
    fn a_restart_forgets_groups_but_sleep_does_not() {
        let zombie = without_path(process(SLACK, 60));
        let mut feed = Feed::with_slack();
        feed.scan(&[process(SLACK, 60)]);
        feed.time.total_ns += 3_600_000_000_000;
        assert_eq!(
            feed.scan(std::slice::from_ref(&zombie)),
            [bundle("com.slack")]
        );

        for boot_id in [Some("second boot".to_string()), None] {
            let mut feed = Feed::with_slack();
            feed.scan(&[process(SLACK, 60)]);
            feed.time.boot_id = boot_id;
            assert_eq!(
                feed.scan(std::slice::from_ref(&zombie)),
                [Group::Single(zombie.id)]
            );
            assert!(feed.groups.apps.is_empty());
        }
    }

    #[test]
    fn an_app_is_only_looked_up_once_while_it_runs() {
        let tool = "/Users/me/Tool.app";
        let program = format!("{tool}/Contents/MacOS/Tool");
        let mut feed = Feed::with_slack();
        for turn in 0..10 {
            // It gets a bundle ID later, but the first answer counts, even if it was none.
            if turn == 5 {
                let id = "com.tool".to_string();
                feed.bundle_ids.insert(tool.to_string(), id);
            }
            // New processes each time, and one scan in between that misses them all.
            let groups = feed.scan(&[
                process(SLACK, 100 + turn),
                process(SLACK, 200 + turn),
                process(&program, 300 + turn),
            ]);
            assert_eq!(
                groups,
                [bundle("com.slack"), bundle("com.slack"), folder(tool)]
            );
            feed.scan(&[]);
        }
        assert_eq!(*feed.asked.borrow(), ["/Applications/Slack.app", tool]);

        // Once it's really gone, a new start asks again.
        feed.scan(&[]);
        assert_eq!(feed.group_at(&program), bundle("com.tool"));
    }

    #[test]
    fn only_the_last_two_scans_are_remembered() {
        let mut feed = Feed::new(&[]);
        for turn in 0..500 {
            // Every scan has 100 new processes, from 50 new apps.
            let processes: Vec<_> = (0..100)
                .map(|i| {
                    let path = format!("/Users/me/{turn}/{}.app/Contents/MacOS/x", i / 2);
                    process(&path, 1_000 + turn * 100 + i)
                })
                .collect();
            feed.scan(&processes);
            assert!(feed.groups.known.len() <= 200);
            assert!(feed.groups.apps.len() <= 100);
        }
        // Certainly gone, so there's no need to wait for a second miss.
        let last: Vec<_> = feed.groups.known.values().map(|known| known.id).collect();
        feed.scan_with_exits(&[], &last);
        assert_eq!(feed.groups.known.len(), 0);
        assert_eq!(feed.groups.apps.len(), 0);
    }
}
