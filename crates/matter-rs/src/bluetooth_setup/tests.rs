//! Tests of the commands, on a file in a directory of their own and a machine that only
//! notes what it is asked. Nothing here needs root, touches `/etc` or runs systemctl.

use std::cell::{Cell, RefCell};
use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};

use super::{Action, How, Machine, act};

const CONF: &str =
    "[General]\n#ReverseServiceDiscovery = true\n[LE]\nConnectionSupervisionTimeout = 100\n";
const YES: How = How {
    yes: true,
    dry_run: false,
};
const ASK: How = How {
    yes: false,
    dry_run: false,
};
const DRY: How = How {
    yes: false,
    dry_run: true,
};

type AtQuestion = Box<dyn Fn()>;

struct Fake {
    root: bool,
    systemd: bool,
    /// What is typed at the question; `None` is no terminal.
    answer: Option<&'static str>,
    /// Happens while the question stands.
    at_question: Option<AtQuestion>,
    asked: Cell<usize>,
    failure: Option<&'static str>,
    /// What the file held at each restart.
    restarts: RefCell<Vec<String>>,
    path: PathBuf,
}

struct Scene {
    directory: PathBuf,
    path: PathBuf,
    machine: Fake,
}

impl Drop for Scene {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

impl Machine for Fake {
    fn is_root(&self) -> bool {
        self.root
    }

    fn has_systemd(&self) -> bool {
        self.systemd
    }

    fn ask(&self, _question: &str) -> Result<Option<String>, String> {
        self.asked.set(self.asked.get() + 1);
        if let Some(happens) = &self.at_question {
            happens();
        }
        Ok(self.answer.map(String::from))
    }

    fn restart(&self) -> Result<(), String> {
        let text = fs::read_to_string(&self.path).unwrap_or_default();
        self.restarts.borrow_mut().push(text);
        self.failure.map_or(Ok(()), |said| Err(said.to_owned()))
    }
}

impl Scene {
    fn new(name: &str, content: Option<&str>) -> Self {
        let directory = std::env::temp_dir().join(format!(
            "matter-rs-bluetooth-setup-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).expect("a directory for the test");
        let path = directory.join("main.conf");
        if let Some(content) = content {
            fs::write(&path, content).expect("the file");
        }
        Self {
            machine: Fake {
                root: true,
                systemd: true,
                answer: None,
                at_question: None,
                asked: Cell::new(0),
                failure: None,
                restarts: RefCell::new(Vec::new()),
                path: path.clone(),
            },
            directory,
            path,
        }
    }

    /// Runs the command and gives what it printed.
    fn run(&self, action: Action) -> Result<String, String> {
        let mut out = Vec::new();
        act(action, &self.path, &self.machine, &mut out)?;
        Ok(String::from_utf8(out).expect("text"))
    }

    fn text(&self) -> String {
        fs::read_to_string(&self.path).expect("the file")
    }

    fn restarts(&self) -> usize {
        self.machine.restarts.borrow().len()
    }

    /// The names in the directory, sorted.
    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.directory)
            .expect("the directory")
            .map(|entry| {
                let name = entry.expect("an entry").file_name();
                name.into_string().expect("a name")
            })
            .collect();
        names.sort();
        names
    }

    fn assert_untouched(&self, content: &str) {
        assert_eq!(self.text(), content);
        assert_eq!(self.files(), ["main.conf"]);
        assert_eq!(self.restarts(), 0);
    }
}

fn copy_of(path: &Path) -> String {
    fs::read_to_string(path.with_file_name("main.conf.before-matter-rs")).expect("the copy")
}

#[test]
fn setup_shows_asks_writes_and_restarts_and_undo_gives_the_file_back() {
    let mut scene = Scene::new("round", Some(CONF));
    scene.machine.answer = Some("y\n");
    let said = scene.run(Action::Setup(ASK)).expect("a setup");
    for part in [
        "[General] ReverseServiceDiscovery: not set -> false",
        "[LE] ConnectionSupervisionTimeout: 100 -> 400 (4 s)",
        "are disconnected",
        "main.conf.before-matter-rs",
        "restarted BlueZ",
        "`matter-rs bluetooth undo`",
    ] {
        assert!(said.contains(part), "{part} is not in {said}");
    }
    assert!(said.find("are disconnected") < said.find("wrote"));
    assert_eq!(scene.machine.asked.get(), 1);
    assert_eq!(copy_of(&scene.path), CONF);
    // BlueZ was restarted once, with the new file in place.
    assert_eq!(*scene.machine.restarts.borrow(), [scene.text()]);
    assert_ne!(scene.text(), CONF);

    let said = scene.run(Action::Undo(ASK)).expect("an undo");
    assert!(
        said.contains("ReverseServiceDiscovery: taken out"),
        "{said}"
    );
    assert!(
        said.contains("ConnectionSupervisionTimeout: back to 100"),
        "{said}"
    );
    assert!(!said.contains("Linux keeps"), "{said}");
    assert_eq!(scene.machine.asked.get(), 2);
    assert_eq!(scene.restarts(), 2);
    assert_eq!(scene.text(), CONF);
    assert_eq!(scene.files(), ["main.conf"], "nothing is left over");
}

/// The kernel is told a timeout and never to forget one.
#[test]
fn undo_says_that_the_timeout_stays_until_the_adapter_comes_back() {
    let scene = Scene::new("kernel", Some("[General]\n[LE]\n"));
    scene.run(Action::Setup(YES)).expect("a setup");
    let said = scene.run(Action::Undo(YES)).expect("an undo");
    assert!(said.contains("Linux keeps the 4 s"), "{said}");
}

#[test]
fn a_second_setup_and_a_second_undo_change_nothing_and_restart_nothing() {
    let scene = Scene::new("second", Some(CONF));
    scene.run(Action::Setup(YES)).expect("a setup");
    let (text, inode) = (scene.text(), fs::metadata(&scene.path).unwrap().ino());
    let said = scene.run(Action::Setup(ASK)).expect("nothing to do");
    assert!(said.contains("nothing to change"), "{said}");
    assert_eq!(scene.text(), text);
    assert_eq!(fs::metadata(&scene.path).unwrap().ino(), inode);
    assert_eq!((scene.restarts(), scene.machine.asked.get()), (1, 0));

    scene.run(Action::Undo(YES)).expect("an undo");
    let said = scene.run(Action::Undo(ASK)).expect("nothing to do");
    assert!(said.contains("nothing to take back"), "{said}");
    assert_eq!((scene.restarts(), scene.machine.asked.get()), (2, 0));
}

#[test]
fn a_dry_run_and_show_write_nothing_and_need_no_root() {
    let mut scene = Scene::new("dry", Some(CONF));
    scene.machine.root = false;
    let said = scene.run(Action::Setup(DRY)).expect("a dry run");
    assert!(said.contains("not set -> false"), "{said}");
    assert!(said.contains("nothing was changed"), "{said}");
    // `--yes` beside it changes nothing about that.
    let both = How {
        yes: true,
        dry_run: true,
    };
    scene.run(Action::Setup(both)).expect("a dry run");
    let said = scene.run(Action::Show).expect("a show");
    assert_eq!(said.matches("(not in place)").count(), 2, "{said}");
    scene.assert_untouched(CONF);

    scene.machine.root = true;
    scene.run(Action::Setup(YES)).expect("a setup");
    scene.machine.root = false;
    let (text, files) = (scene.text(), scene.files());
    let said = scene.run(Action::Undo(DRY)).expect("a dry run");
    assert!(said.contains("taken out"), "{said}");
    let said = scene.run(Action::Show).expect("a show");
    assert_eq!(said.matches("(in place, set by").count(), 2, "{said}");
    assert_eq!((scene.text(), scene.files()), (text, files));
    assert_eq!((scene.restarts(), scene.machine.asked.get()), (1, 0));
}

#[test]
fn show_tells_settings_made_by_hand_and_a_file_bluez_does_not_read() {
    let by_hand =
        "[General]\nReverseServiceDiscovery = false\nConnectionSupervisionTimeout = 400\n";
    let scene = Scene::new("show", Some(by_hand));
    let said = scene.run(Action::Show).expect("a show");
    assert!(said.contains("(in place, not set by"), "{said}");
    assert!(
        said.contains("Line 3 has ConnectionSupervisionTimeout in [General]"),
        "{said}"
    );
    fs::write(&scene.path, "nonsense\n").unwrap();
    let said = scene.run(Action::Show).expect("a show");
    assert!(said.contains("does not read this file: line 1"), "{said}");
    fs::remove_file(&scene.path).unwrap();
    let said = scene.run(Action::Show).expect("a show");
    assert!(said.contains("does not exist"), "{said}");
}

#[test]
fn whoever_is_not_root_is_refused() {
    let mut scene = Scene::new("root", Some(CONF));
    scene.machine.root = false;
    for (action, command) in [
        (Action::Setup(YES), "`sudo matter-rs bluetooth setup`"),
        (Action::Undo(YES), "`sudo matter-rs bluetooth undo`"),
    ] {
        let refused = scene.run(action).expect_err("a refusal");
        assert!(refused.contains("only root"), "{refused}");
        assert!(refused.contains(command), "{refused}");
    }
    scene.assert_untouched(CONF);
}

#[test]
fn without_a_yes_nothing_is_changed() {
    let mut scene = Scene::new("no", Some(CONF));
    for answer in ["n\n", "\n", "", "yess\n"] {
        scene.machine.answer = Some(answer);
        let refused = scene.run(Action::Setup(ASK)).expect_err("a no");
        assert_eq!(refused, "nothing was changed");
    }
    // Nobody to ask is no yes, and not waited for.
    scene.machine.answer = None;
    let refused = scene.run(Action::Setup(ASK)).expect_err("no terminal");
    assert!(refused.contains("no terminal"), "{refused}");
    assert!(refused.contains("bluetooth setup --yes"), "{refused}");
    scene.assert_untouched(CONF);
}

#[test]
fn a_failed_restart_says_what_is_written_and_what_is_left_to_do() {
    let mut scene = Scene::new("restart", Some(CONF));
    scene.machine.failure = Some("Unit bluetooth.service is masked.");
    for action in [Action::Setup(YES), Action::Undo(YES)] {
        let failed = scene.run(action).expect_err("a failure");
        for part in [
            "main.conf is written",
            "Unit bluetooth.service is masked.",
            "Left to do",
            "`systemctl restart bluetooth`",
        ] {
            assert!(failed.contains(part), "{part} is not in {failed}");
        }
    }
    assert_eq!(scene.text(), CONF, "the undo was written too");
}

#[test]
fn without_systemd_the_user_is_told_to_restart_before_and_after() {
    let mut scene = Scene::new("systemd", Some(CONF));
    scene.machine.systemd = false;
    let said = scene.run(Action::Setup(YES)).expect("a setup");
    assert!(said.contains("does not run systemd"), "{said}");
    assert!(said.contains("left to do: restart"), "{said}");
    assert!(!said.contains("restarted BlueZ"), "{said}");
    assert_eq!(scene.restarts(), 0);
    assert_ne!(scene.text(), CONF);
}

#[test]
fn a_missing_file_is_made_and_deleted_again() {
    let scene = Scene::new("missing", None);
    let said = scene.run(Action::Setup(YES)).expect("a setup");
    assert!(said.contains("There is no "), "{said}");
    assert_eq!(scene.files(), ["main.conf"]);
    let mode = fs::metadata(&scene.path).unwrap().mode() & 0o7777;
    assert_eq!(mode, 0o644);
    let made = scene.text();
    assert!(
        scene
            .run(Action::Show)
            .unwrap()
            .contains("(in place, set by")
    );

    let said = scene.run(Action::Undo(YES)).expect("an undo");
    assert!(said.contains("deleted "), "{said}");
    assert!(scene.files().is_empty());
    assert_eq!(scene.restarts(), 2);

    // Not when somebody else has put something into it.
    fs::write(&scene.path, format!("{made}[Policy]\nAutoEnable = true\n")).unwrap();
    scene.run(Action::Undo(YES)).expect("an undo");
    assert_eq!(scene.text(), "[Policy]\nAutoEnable = true\n");
}

#[test]
fn a_machine_without_bluez_is_told_so() {
    let mut scene = Scene::new("bluez", None);
    scene.path = scene.directory.join("bluetooth/main.conf");
    let refused = scene.run(Action::Setup(YES)).expect_err("a refusal");
    assert!(refused.contains("is not installed"), "{refused}");
    assert!(scene.files().is_empty());
}

#[test]
fn mode_owner_and_a_symbolic_link_stay() {
    let scene = Scene::new("link", None);
    let real = scene.directory.join("real.conf");
    fs::write(&real, CONF).unwrap();
    fs::set_permissions(&real, Permissions::from_mode(0o640)).unwrap();
    symlink("real.conf", &scene.path).unwrap();
    let before = fs::metadata(&real).unwrap();

    scene.run(Action::Setup(YES)).expect("a setup");
    let target = fs::read_link(&scene.path).expect("still a link");
    assert_eq!(target, Path::new("real.conf"));
    assert_eq!(
        scene.files(),
        ["main.conf", "real.conf", "real.conf.before-matter-rs"]
    );
    for name in ["real.conf", "real.conf.before-matter-rs"] {
        let after = fs::metadata(scene.directory.join(name)).unwrap();
        assert_eq!(
            (after.mode(), after.uid(), after.gid()),
            (before.mode(), before.uid(), before.gid())
        );
    }
    scene.run(Action::Undo(YES)).expect("an undo");
    assert_eq!(fs::read_to_string(&real).unwrap(), CONF);
    assert_eq!(scene.files(), ["main.conf", "real.conf"]);

    fs::remove_file(&real).unwrap();
    let refused = scene.run(Action::Setup(YES)).expect_err("a refusal");
    assert!(
        refused.contains("link to a file that does not"),
        "{refused}"
    );
    assert_eq!(scene.files(), ["main.conf"]);
}

#[test]
fn something_that_is_no_configuration_file_is_refused() {
    let scene = Scene::new("other", None);
    fs::create_dir(&scene.path).unwrap();
    let refused = scene.run(Action::Setup(YES)).expect_err("a directory");
    assert!(refused.contains("no ordinary file"), "{refused}");
    fs::remove_dir(&scene.path).unwrap();

    fs::write(&scene.path, vec![b'#'; 1024 * 1024 + 1]).unwrap();
    let refused = scene.run(Action::Setup(YES)).expect_err("too large");
    assert!(refused.contains("is larger"), "{refused}");

    fs::write(&scene.path, "[General]\nnonsense\n").unwrap();
    let refused = scene.run(Action::Setup(YES)).expect_err("unreadable");
    assert!(refused.contains("was not changed: line 2"), "{refused}");
    scene.assert_untouched("[General]\nnonsense\n");
}

/// The new content is written beside the file. When that fails the file is whole.
#[test]
fn a_write_that_fails_leaves_the_file_whole() {
    let scene = Scene::new("write", Some(CONF));
    scene.run(Action::Setup(YES)).expect("a setup");
    let text = scene.text();
    // A directory in the way of the new file.
    let in_the_way = scene.directory.join("main.conf.matter-rs-new");
    fs::create_dir(&in_the_way).unwrap();
    let failed = scene.run(Action::Undo(YES)).expect_err("a failure");
    assert!(failed.contains("cannot write"), "{failed}");
    assert_eq!(scene.text(), text);
    assert_eq!(scene.restarts(), 1);
    fs::remove_dir(&in_the_way).unwrap();

    // What a run that was cut off left there is no obstacle.
    fs::write(&in_the_way, "[Gen").unwrap();
    scene.run(Action::Undo(YES)).expect("an undo");
    assert_eq!(scene.text(), CONF);
    assert_eq!(scene.files(), ["main.conf"]);
}

#[test]
fn a_file_changed_while_the_question_stands_is_not_written() {
    let mut scene = Scene::new("meanwhile", Some(CONF));
    let theirs = format!("{CONF}[Policy]\n");
    let (path, content) = (scene.path.clone(), theirs.clone());
    scene.machine.answer = Some("yes\n");
    scene.machine.at_question = Some(Box::new(move || fs::write(&path, &content).unwrap()));
    let refused = scene.run(Action::Setup(ASK)).expect_err("a refusal");
    assert!(refused.contains("in the meantime"), "{refused}");
    scene.assert_untouched(&theirs);
}

/// An upgrade of `bluez` that brings its own file: `undo` leaves it alone, and the next setup
/// keeps a copy of the new file, not of the old one.
#[test]
fn a_file_replaced_by_an_upgrade_is_not_mixed_with_the_old_one() {
    let scene = Scene::new("upgrade", Some(CONF));
    scene.run(Action::Setup(YES)).expect("a setup");
    let new = "[General]\n#New = 1\n[LE]\n";
    fs::write(&scene.path, new).unwrap();
    scene.run(Action::Undo(YES)).expect("nothing to do");
    assert_eq!(scene.text(), new);
    assert_eq!(copy_of(&scene.path), CONF);

    scene.run(Action::Setup(YES)).expect("a setup");
    assert_eq!(copy_of(&scene.path), new);
    // The copy stays while it differs from the file, and is named.
    let theirs = scene.text().replace("#New", "New");
    fs::write(&scene.path, &theirs).unwrap();
    let said = scene.run(Action::Undo(YES)).expect("an undo");
    assert_eq!(scene.text(), new.replace("#New", "New"));
    assert!(said.contains("is still there"), "{said}");
    assert_eq!(copy_of(&scene.path), new);
}
