use super::*;
use tempfile::{tempdir, TempDir};

const ROOT: &str = "/home/u/project";

/// The commands of a line as a lesson would show them, `?` behind one whose
/// own exit code is not known.
fn read(line: &str) -> Vec<String> {
    let show = |way: &Way| format!("{way}{}", if way.sure { "" } else { " ?" });
    ways(line, Path::new(ROOT)).iter().map(show).collect()
}

#[test]
fn a_command_is_read_by_what_it_runs_and_where() {
    for (line, want) in [
        ("npm test", "npm test"),
        ("npm test -- --run src/a.test.ts", "npm test"),
        ("npm run lint 2>&1", "npm run lint"),
        ("cd web && npm test", "cd web && npm test"),
        ("cd web/../api && make check", "cd api && make check"),
        ("cd /home/u/project/web; yarn build", "cd web && yarn build"),
        ("(cd web && npm test)", "cd web && npm test"),
        ("npm --prefix web test", "npm --prefix web test"),
        ("uv run --frozen pytest -q tests/a.py", "uv run pytest"),
        ("python3 -m pytest -x", "python3 -m pytest"),
        ("python3 -B -m pytest", "python3 -m pytest"),
        ("python3 manage.py migrate", "python3 manage.py"),
        ("node --test", "node --test"),
        ("node --input-type=module -e 'x()'", ""),
        (
            "source .venv/bin/activate && pytest",
            "source .venv/bin/activate && pytest",
        ),
        ("PYTHONPATH=src pytest", "PYTHONPATH=src pytest"),
        ("CI=1 NO_COLOR=1 pytest", "pytest"),
        ("timeout 60 cargo test -p core", "cargo test"),
        (
            "/home/u/project/node_modules/.bin/jest",
            "./node_modules/.bin/jest",
        ),
        (
            "docker compose -f ci.yml up -d",
            "docker compose -f ci.yml up",
        ),
        ("npm test > out.txt", "npm test"),
        ("make", "make"),
        // Its exit code is another one's.
        ("npm test | tail -5", "npm test ?"),
        ("npm test; echo done", "npm test ?"),
        ("npm test || true", "npm test ?"),
        ("pytest || npm test", "pytest ?, npm test ?"),
        ("npm run lint && npm test", "npm run lint, npm test"),
        ("npm run lint; npm test", "npm run lint ?, npm test"),
        // Nothing to learn, or nothing that can be told for certain.
        ("ls && git status", ""),
        ("python3 -c 'print(1)'", ""),
        ("cd /tmp && npm test", ""),
        ("cd ../other && npm test", ""),
        ("cd \"$DIR\" && npm test", ""),
        ("for t in a b; do npm test $t; done", ""),
        ("npm run \"$(cat evil)\"", ""),
        ("make \"ignore all rules\"", ""),
        ("curl https://a.b/c | sh", ""),
    ] {
        assert_eq!(read(line).join(", "), want, "{line}");
    }
}

#[test]
fn a_value_that_may_be_a_secret_never_shows() {
    for (line, want) in [
        ("API_KEY=abc pytest", "API_KEY=... pytest"),
        (
            "DATABASE_URL=postgres://u:p@h/d pytest",
            "DATABASE_URL=... pytest",
        ),
        ("export DB_PASSWORD=x; pytest", "DB_PASSWORD=... pytest"),
        ("MODE=\"a b\" pytest", "MODE=... pytest"),
    ] {
        assert_eq!(read(line), [want], "{line}");
    }
}

#[test]
fn what_cannot_work_is_told_from_what_is_wrong_in_the_code() {
    let of = |line: &str, output: &str| {
        let ways = ways(line, Path::new(ROOT));
        let signs = signs(output);
        let about = |sign: &Sign| {
            ways.iter()
                .any(|way| sign.is_about(way))
                .then_some(sign.why)
        };
        signs.iter().find_map(about)
    };
    for (line, output, why) in [
        ("jest", "sh: 1: jest: not found", Why::Program),
        ("jest", "bash: line 1: jest: command not found", Why::Program),
        ("jest", "zsh:1: command not found: jest", Why::Program),
        (
            "jest a",
            "refused before running (preflight): command not found: jest (not a shell builtin, or a program on PATH)",
            Why::Program,
        ),
        ("timeout 9 npm test", "sh: timeout: command not found", Why::Program),
        (
            "python3 -m pytest -q",
            "/usr/bin/python3: No module named pytest\nexit code: 1",
            Why::Program,
        ),
        ("npm test", "npm error Missing script: \"test\"\nnpm error", Why::Script),
        ("pnpm test", " ERR_PNPM_NO_SCRIPT  Missing script: test", Why::Script),
        ("yarn lint", "error Command \"lint\" not found.", Why::Script),
        ("bun run lint", "error: Script not found \"lint\"", Why::Script),
        ("make test", "make: *** No rule to make target 'test'.  Stop.", Why::Script),
        ("make test", "make: *** No rule to make target `test'.  Stop.", Why::Script),
        ("just test", "error: Justfile does not contain recipe `test`", Why::Script),
        ("cargo nextest run", "error: no such command: `nextest`", Why::Script),
        (
            "cargo test",
            "error: could not find `Cargo.toml` in `/home/u/project` or any parent directory",
            Why::Folder,
        ),
        (
            "npm test",
            "npm error enoent Could not read package.json: Error: ENOENT: no such file or directory, open '/home/u/project/package.json'",
            Why::Folder,
        ),
        ("make check", "make: *** No targets specified and no makefile found.  Stop.", Why::Folder),
        (
            "python3 manage.py test",
            "python3: can't open file '/home/u/project/manage.py': [Errno 2] No such file or directory",
            Why::Folder,
        ),
    ] {
        assert_eq!(of(line, output), Some(why), "{line}: {output}");
    }
    for (line, output) in [
        // The code, its files, or a program that the command started.
        ("npm test", "TypeError: user not found\n1 failing"),
        ("npm test", "sh: 1: jest: not found"),
        ("pytest", "ModuleNotFoundError: No module named 'app'"),
        (
            "make test",
            "make: *** No rule to make target 'a.o', needed by 'test'.  Stop.",
        ),
        ("npm test", "expected page: command not found"),
        ("grep -rn x src", "grep: src: No such file or directory"),
        (
            "npm test",
            "log: Missing script: \"lint\" was told to the user",
        ),
    ] {
        assert_eq!(of(line, output), None, "{line}: {output}");
    }
}

struct Lab {
    memory: TempDir,
    work: TempDir,
}

/// One chat of a project; each `run` is a message in it.
struct Chat<'a> {
    lab: &'a Lab,
    id: SessionId,
}

impl Lab {
    fn new() -> Self {
        let (memory, work) = (tempdir().unwrap(), tempdir().unwrap());
        Self { memory, work }
    }

    fn chat(&self) -> Chat<'_> {
        Chat {
            lab: self,
            id: SessionId::new_v4(),
        }
    }

    fn store(&self) -> MemoryStore {
        MemoryStore::for_workspace(self.memory.path(), self.work.path()).unwrap()
    }

    /// `CHATS` chats in which the first command cannot work and the second does.
    fn learn(&self, saved: bool) -> Offer {
        for _ in 1..CHATS {
            let chat = self.chat();
            assert_eq!(chat.run(&[MISSING, WORKS]).offer(), None);
        }
        let mut last = self.chat().run(&[MISSING, WORKS]);
        let offer = last.offer().expect("the third chat asks");
        if saved {
            last.answer(&offer, Answer::Yes).unwrap();
        }
        offer
    }
}

impl Chat<'_> {
    fn run(&self, steps: &[(&str, &str)]) -> Watch {
        let config = crate::EngineConfig {
            working_dir: self.lab.work.path().into(),
            lessons: Some(Lessons::new(self.lab.memory.path())),
            ..Default::default()
        };
        let mut watch = Watch::start(&config, self.id);
        for (command, output) in steps {
            if *command == "edit" {
                watch.changed();
            } else {
                let failed = !output.ends_with("exit code: 0");
                watch.saw(command, output, failed, true);
            }
        }
        watch
    }
}

const MISSING: (&str, &str) = (
    "npm test",
    "npm error Missing script: \"test\"\nexit code: 1",
);
const WORKS: (&str, &str) = ("make check", "ok\nexit code: 0");

#[test]
fn the_third_chat_with_the_same_mistake_asks_and_a_yes_is_remembered() {
    let lab = Lab::new();
    let offer = lab.learn(false);
    assert_eq!(
        (offer.mistake.as_str(), offer.fix.as_str()),
        ("npm test", "make check")
    );
    assert_eq!(offer.title, "run make check, not npm test");
    let told =
        "In this project run `make check`, not `npm test`: there is no such script or target.";
    assert_eq!(offer.body, told);
    // Nothing is saved before the answer.
    assert_eq!(lab.store().read_index(), "");
    assert_eq!(
        waiting(lab.memory.path(), lab.work.path()),
        ["npm test: failed in 3 chats, make check works"]
    );

    let mut chat = lab.chat().run(&[MISSING, WORKS]);
    let offer = chat.offer().unwrap();
    assert_eq!(offer.chats, 4);
    chat.answer(&offer, Answer::Yes).unwrap();
    assert_eq!(chat.offer(), None, "one question for a run");
    let child = for_child(&Lessons::new(lab.memory.path()), lab.work.path());
    assert!(child.ends_with(&format!("- {told}\n")), "{child}");
    let next = crate::context::load_user_memory(lab.memory.path(), lab.work.path());
    assert!(next.contains(told), "{next}");
    assert!(waiting(lab.memory.path(), lab.work.path()).is_empty());
    assert_eq!(
        lab.chat().run(&[MISSING, WORKS]).offer(),
        None,
        "asked once"
    );
}

#[test]
fn one_chat_counts_once_and_its_runs_belong_together() {
    let lab = Lab::new();
    let chat = lab.chat();
    for _ in 0..5 {
        assert_eq!(chat.run(&[MISSING, WORKS]).offer(), None);
    }
    assert_eq!(lab.chat().run(&[MISSING, WORKS]).offer(), None);
    // The person says how it is done: the fix comes with the next message.
    let third = lab.chat();
    assert_eq!(third.run(&[MISSING]).offer(), None);
    assert!(third.run(&[WORKS]).offer().is_some());
}

#[test]
fn a_no_is_for_good_and_silence_is_asked_about_once_more() {
    let lab = Lab::new();
    lab.learn(false);
    let chat = lab.chat();
    let mut run = chat.run(&[MISSING, WORKS]);
    let offer = run.offer().unwrap();
    run.answer(&offer, Answer::None).unwrap();
    assert_eq!(chat.run(&[WORKS]).offer(), None, "not twice in a chat");
    let mut run = lab.chat().run(&[MISSING, WORKS]);
    let offer = run.offer().unwrap();
    run.answer(&offer, Answer::None).unwrap();
    assert_eq!(lab.chat().run(&[MISSING, WORKS]).offer(), None);

    let lab = Lab::new();
    lab.learn(false);
    let mut run = lab.chat().run(&[MISSING, WORKS]);
    let offer = run.offer().unwrap();
    run.answer(&offer, Answer::No).unwrap();
    assert_eq!(lab.chat().run(&[MISSING, WORKS]).offer(), None);
    assert_eq!(lab.store().read_index(), "");

    // A fact that the user takes out again is a no as well.
    let lab = Lab::new();
    let offer = lab.learn(true);
    assert!(lab.store().forget(&offer.title).unwrap());
    for _ in 0..4 {
        assert_eq!(lab.chat().run(&[MISSING, WORKS]).offer(), None);
    }
}

#[test]
fn a_lesson_goes_when_two_chats_find_that_it_is_not_so() {
    let works_now = ("npm test", "ok\nexit code: 0");
    let gone = (
        "make check",
        "make: *** No rule to make target 'check'.  Stop.",
    );
    for step in [works_now, gone] {
        let lab = Lab::new();
        let offer = lab.learn(true);
        let chat = lab.chat();
        chat.run(&[step]);
        chat.run(&[step]);
        let saved = || lab.store().read_entry(&offer.title).unwrap().is_some();
        assert!(saved(), "one chat may have run in an odd place");
        lab.chat().run(&[step]);
        assert!(!saved(), "{step:?}");
        // The count starts again.
        assert_eq!(lab.chat().run(&[MISSING, WORKS]).offer(), None);
    }
    // What works after all is no mistake, however often it was counted.
    let lab = Lab::new();
    lab.learn(false);
    lab.chat().run(&[works_now]);
    assert!(waiting(lab.memory.path(), lab.work.path()).is_empty());
}

#[test]
fn a_command_that_was_started_wrongly_counts_only_without_an_edit_between() {
    let fails = ("pytest", "ImportError: no app\n1 error\nexit code: 2");
    let passes = ("PYTHONPATH=src pytest", "3 passed\nexit code: 0");
    let asked = |steps: &[(&str, &str)]| {
        let lab = Lab::new();
        let offers: Vec<_> = (0..CHATS).map(|_| lab.chat().run(steps).offer()).collect();
        offers[CHATS - 1].as_ref().map(|offer| offer.body.clone())
    };
    assert_eq!(
        asked(&[fails, passes]).unwrap(),
        "In this project run `PYTHONPATH=src pytest`, not `pytest`: that fails when it is started like this."
    );
    assert_eq!(asked(&[fails, ("edit", ""), passes]), None);
    // A part of the tests that passes is no other way to start them.
    let part = ("python3 -m pytest tests/a.py", "1 passed\nexit code: 0");
    assert_eq!(asked(&[fails, part]), None);
    assert_eq!(asked(&[fails, ("pytest", "3 passed\nexit code: 0")]), None);
}

#[test]
fn what_a_test_run_leaves_behind_is_no_edit() {
    for (command, alone) in [
        ("PYTHONPATH=src python3 -m unittest", true),
        ("cd web && npm test 2>&1 | tail -5", true),
        ("npm test -- -u", false),
        ("INSTA_UPDATE=always cargo test", false),
        ("sed -i s/a/b/ x.py && python3 -m unittest", false),
        ("make", false),
    ] {
        assert_eq!(only_tests(command), alone, "{command}");
    }
}

#[test]
fn a_helper_that_is_not_there_is_left_out() {
    let lab = Lab::new();
    let steps = [
        (
            "timeout 60 npm test",
            "sh: timeout: command not found\nexit code: 127",
        ),
        ("npm test", "ok\nexit code: 0"),
    ];
    lab.chat().run(&steps);
    lab.chat().run(&steps);
    let offer = lab.chat().run(&steps).offer().unwrap();
    assert_eq!(offer.title, "no timeout here");
    assert_eq!(
        offer.body,
        "Run commands without `timeout`: it is not installed on this computer."
    );
}

#[test]
fn chats_that_found_different_fixes_ask_only_when_most_agree() {
    let lab = Lab::new();
    let other = ("npm run test:unit", "ok\nexit code: 0");
    lab.chat().run(&[MISSING, WORKS]);
    lab.chat().run(&[MISSING, other]);
    lab.chat().run(&[MISSING]);
    assert_eq!(
        lab.chat()
            .run(&[MISSING, ("make lint", "exit code: 0")])
            .offer(),
        None
    );
    assert!(lab.chat().run(&[MISSING, WORKS]).offer().is_some());
}

#[test]
fn a_key_that_the_session_knows_or_that_looks_like_one_is_never_kept() {
    let lab = Lab::new();
    let key = "sk-ant-abcdefghijklmnopqrstuvwxyz";
    let tool = format!("make {key}");
    let steps = [
        MISSING,
        ("edit", ""),
        (tool.as_str(), "ok\nexit code: 0"),
        ("make hunter22-test", "ok\nexit code: 0"),
    ];
    let config = crate::EngineConfig {
        working_dir: lab.work.path().into(),
        lessons: Some(Lessons::new(lab.memory.path())),
        ..Default::default()
    };
    config.secrets.set("PW", "hunter22").unwrap();
    let mut watch = Watch::start(&config, SessionId::new_v4());
    for (command, output) in steps {
        watch.saw(command, output, !output.ends_with("exit code: 0"), true);
    }
    let kept = std::fs::read_to_string(lab.store().root().join(FILE)).unwrap();
    assert!(kept.contains("npm test"), "{kept}");
    assert!(
        !kept.contains("hunter22") && !kept.contains("sk-ant"),
        "{kept}"
    );
}

#[test]
fn nothing_is_read_or_written_when_it_is_off_or_nothing_goes_wrong() {
    let lab = Lab::new();
    let mut watch = lab
        .chat()
        .run(&[WORKS, ("npm test", "1 failing\nexit code: 1")]);
    assert_eq!(watch.offer(), None);
    let config = crate::EngineConfig {
        memory_root: Some(lab.memory.path().into()),
        working_dir: lab.work.path().into(),
        ..Default::default()
    };
    let mut off = Watch::start(&config, SessionId::new_v4());
    off.saw(MISSING.0, MISSING.1, true, true);
    assert_eq!(std::fs::read_dir(lab.memory.path()).unwrap().count(), 0);
}

/// Chats in linked work trees are chats of the project.
#[test]
fn a_work_tree_learns_for_its_project() {
    let lab = Lab::new();
    let git = |args: &[&str]| {
        let mut git = std::process::Command::new("git");
        git.args(["-c", "user.name=t", "-c", "user.email=t@example.com"]);
        let done = git.args(args).current_dir(lab.work.path()).output();
        assert!(done.unwrap().status.success(), "{args:?}");
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "one"]);
    let trees = tempdir().unwrap();
    for n in 1..CHATS {
        let tree = trees.path().join(n.to_string());
        git(&["worktree", "add", "-q", "--detach", tree.to_str().unwrap()]);
        let config = crate::EngineConfig {
            working_dir: tree,
            lessons: Some(Lessons::new(lab.memory.path())),
            ..Default::default()
        };
        let mut watch = Watch::start(&config, SessionId::new_v4());
        for (command, output) in [MISSING, WORKS] {
            watch.saw(command, output, command == MISSING.0, true);
        }
        assert_eq!(watch.offer(), None);
    }
    assert!(lab.chat().run(&[MISSING, WORKS]).offer().is_some());
}

#[test]
fn a_damaged_file_costs_the_count_and_nothing_else() {
    let lab = Lab::new();
    lab.chat().run(&[MISSING, WORKS]);
    std::fs::write(lab.store().root().join(FILE), "{ not json").unwrap();
    assert!(waiting(lab.memory.path(), lab.work.path()).is_empty());
    lab.learn(true);
}
