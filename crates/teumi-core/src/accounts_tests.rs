use super::*;
use crate::auth::oauth::base64url_nopad;
use serde_json::json;

/// A made-up sign-in: user `user` of workspace `account`.
fn sign_in(account: &str, user: &str, round: u32) -> ChatGptAuth {
    let claims = json!({
        "https://api.openai.com/auth": {"chatgpt_user_id": user, "chatgpt_plan_type": "plus"},
        "https://api.openai.com/profile": {"email": format!("{user}@example.com")},
        "round": round,
    });
    let body = base64url_nopad(claims.to_string().as_bytes());
    ChatGptAuth {
        access_token: format!("h.{body}.s"),
        refresh_token: Some(format!("rt-{user}-{round}")),
        account_id: account.into(),
    }
}

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::at(dir.path().join("auth"));
    (dir, store)
}

fn labels(store: &Store) -> Vec<String> {
    store.sign_ins().into_iter().map(|s| s.label).collect()
}

#[test]
fn one_sign_in_is_kept_as_it_always_was() {
    let (_dir, store) = store();
    assert!(!store.any_sign_in());
    let saved = store.sign_in(&sign_in("a", "jacob1", 1), None).unwrap();
    assert_eq!((saved.number, saved.total, saved.renewed), (1, 1, false));
    // Another one takes its place, as before, and no other file is made.
    store.sign_in(&sign_in("b", "jacob2", 1), None).unwrap();
    assert_eq!(labels(&store), ["ja\u{2026}b2@example.com (plus)"]);
    let files: Vec<_> = std::fs::read_dir(&store.dir).unwrap().collect();
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(store.dir.join("openai.json").exists());
}

#[test]
fn a_backup_keeps_the_first_where_older_versions_look() {
    let (_dir, store) = store();
    let (first, second) = (sign_in("a", "first", 1), sign_in("b", "second", 1));
    store.sign_in(&first, None).unwrap();
    let saved = store.add(&second, None).unwrap();
    assert_eq!((saved.number, saved.total, saved.renewed), (2, 2, false));
    let old = chatgpt::load_at(&store.dir.join("openai.json")).unwrap();
    assert_eq!(old, Some(first.clone()));

    // The order changes, no token moves.
    store.make_first(2).unwrap();
    assert_eq!(store.sign_ins()[0].auth, second);
    let old = chatgpt::load_at(&store.dir.join("openai.json")).unwrap();
    assert_eq!(old, Some(first));
}

#[test]
fn signing_in_to_a_known_account_renews_it_in_its_place() {
    let (_dir, store) = store();
    store.sign_in(&sign_in("a", "first", 1), None).unwrap();
    store.add(&sign_in("b", "second", 1), None).unwrap();
    for (number, renewed) in [
        (2, sign_in("b", "second", 2)),
        (1, sign_in("a", "first", 2)),
    ] {
        let saved = store.sign_in(&renewed, None).unwrap();
        assert_eq!(
            (saved.number, saved.total, saved.renewed),
            (number, 2, true)
        );
        assert_eq!(store.sign_ins()[number - 1].auth, renewed);
    }
    // With several, a new one is not put over one of them.
    let saved = store.sign_in(&sign_in("c", "third", 1), None).unwrap();
    assert_eq!((saved.number, saved.total), (3, 3));
}

#[test]
fn one_person_in_two_workspaces_can_tell_them_apart() {
    let (_dir, store) = store();
    store
        .sign_in(&sign_in("ws-0123456789-aaaa", "ann", 1), None)
        .unwrap();
    store
        .add(&sign_in("ws-0123456789-bbbb", "ann", 1), None)
        .unwrap();
    let labels = labels(&store);
    assert!(
        labels[0].ends_with("aaaa") && labels[1].ends_with("bbbb"),
        "{labels:?}"
    );
}

#[test]
fn two_members_of_one_workspace_are_two_accounts() {
    let (_dir, store) = store();
    store.sign_in(&sign_in("team", "ann", 1), None).unwrap();
    assert_eq!(
        store.add(&sign_in("team", "ben", 1), None).unwrap().total,
        2
    );
}

#[test]
fn signing_out_of_one_keeps_the_others() {
    let (_dir, store) = store();
    store.sign_in(&sign_in("a", "first", 1), None).unwrap();
    store.add(&sign_in("b", "second", 1), None).unwrap();
    store.add(&sign_in("c", "third", 1), None).unwrap();
    store.remove(1).unwrap();
    assert!(store.any_sign_in());
    assert_eq!(
        labels(&store),
        [
            "se\u{2026}nd@example.com (plus)",
            "th\u{2026}d@example.com (plus)"
        ]
    );
    assert!(store
        .remove(3)
        .unwrap_err()
        .to_string()
        .contains("there are 2"));
    assert!(store.remove(0).is_err());
    // The free place is taken by the next one, behind the others.
    assert_eq!(
        store.add(&sign_in("d", "fourth", 1), None).unwrap().number,
        3
    );
    assert!(store.dir.join("openai.json").exists());
    assert!(store.remove_all().unwrap());
    assert!(!store.any_sign_in());
    assert!(!store.remove_all().unwrap());
}

#[test]
fn what_an_older_version_saved_twice_counts_once() {
    let (_dir, store) = store();
    store.sign_in(&sign_in("a", "first", 1), None).unwrap();
    store.add(&sign_in("b", "second", 1), None).unwrap();
    // The older version signs in to the second account over the first.
    save(&store.slot_file(MAIN), &sign_in("b", "second", 2)).unwrap();
    assert_eq!(store.sign_ins().len(), 1);
    store.remove(1).unwrap();
    assert!(!store.any_sign_in(), "the copy went too");
}

#[test]
fn an_account_that_cannot_be_read_is_left_out_and_the_rest_works() {
    let (_dir, store) = store();
    store.sign_in(&sign_in("a", "first", 1), None).unwrap();
    store.add(&sign_in("b", "second", 1), None).unwrap();
    std::fs::write(store.slot_file(MAIN), "{").unwrap();
    std::fs::write(store.dir.join("accounts.json"), "no json").unwrap();
    std::fs::write(store.dir.join("limits.json"), "[]").unwrap();
    assert_eq!(store.sign_ins().len(), 1);
    assert!(store.marks(0).marks.is_empty());
}

#[test]
fn no_list_holds_a_token_and_files_are_private() {
    let (_dir, store) = store();
    let second = sign_in("workspace-id", "second", 1);
    store.sign_in(&sign_in("a", "first", 1), None).unwrap();
    store.add(&second, Some(&second.access_token)).unwrap();
    store.mark(Mark::new(
        CHATGPT,
        &chatgpt_id(&second),
        "m",
        Why::SignIn,
        None,
        now_unix(),
    ));
    for name in ["accounts.json", "limits.json"] {
        let path = store.dir.join(name);
        let text = std::fs::read_to_string(&path).unwrap();
        for secret in ["rt-", &second.access_token, "second@", "workspace-id"] {
            assert!(!text.contains(secret), "{name}: {text}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{name}");
        }
    }
}

#[test]
fn a_mark_ends_is_for_its_model_and_goes_when_the_user_sees_to_it() {
    let (_dir, store) = store();
    let now = now_unix();
    let mark = |model: &str, why, secs| store.mark(Mark::new(CHATGPT, "x", model, why, secs, now));
    mark("sol", Why::UsedUp, Some(300));
    let marks = store.marks(now);
    assert!(marks.of(CHATGPT, "x", Some("sol")).is_some());
    assert!(marks.of(CHATGPT, "x", Some("luna")).is_none());
    assert!(marks.of(CHATGPT, "x", None).is_some());
    assert!(marks.of(CHATGPT, "y", Some("sol")).is_none());
    assert!(store.marks(now + 300).of(CHATGPT, "x", None).is_none());

    // A limit of days is asked about again after an hour, and shown in full.
    mark("sol", Why::UsedUp, Some(3 * 86_400));
    let marks = store.marks(now + 3_599);
    let found = marks.of(CHATGPT, "x", None).unwrap();
    assert_eq!(found.until, Some(now + 3 * 86_400));
    assert!(store.marks(now + 3_600).of(CHATGPT, "x", None).is_none());
    assert_eq!(store.marks(now).marks.len(), 1, "the newer one counts");

    // A refused sign-in is refused for every model.
    mark("sol", Why::SignIn, None);
    store.answered(CHATGPT, "x", "luna");
    assert!(store.marks(now).of(CHATGPT, "x", Some("luna")).is_none());
    mark("sol", Why::UsedUp, None);
    store.forget_marks(CHATGPT, "x");
    assert!(store.marks(now).marks.is_empty());
}

#[test]
fn a_change_of_order_or_a_new_sign_in_forgets_the_mark() {
    let (_dir, store) = store();
    let (first, second) = (sign_in("a", "first", 1), sign_in("b", "second", 1));
    store.sign_in(&first, None).unwrap();
    store.add(&second, None).unwrap();
    let mark = |auth| {
        let mark = Mark::new(
            CHATGPT,
            &chatgpt_id(auth),
            "m",
            Why::SignIn,
            None,
            now_unix(),
        );
        store.mark(mark);
    };
    mark(&first);
    store.sign_in(&sign_in("a", "first", 2), None).unwrap();
    mark(&second);
    store.make_first(2).unwrap();
    assert!(store.marks(now_unix()).marks.is_empty());
}

#[test]
fn further_keys_have_names_that_no_command_gets() {
    assert_eq!(key_var("OPENAI_API_KEY", 1), "OPENAI_API_KEY");
    assert_eq!(key_var("OPENAI_API_KEY", 2), "OPENAI_2_API_KEY");
    for info in auth::provider_registry() {
        for number in 1..=MOST {
            let var = key_var(info.env_var, number);
            assert!(crate::hooks::is_secret_env(&var), "{var}");
        }
    }
    let env = |name: &str| match name {
        "X_API_KEY" | "X_4_API_KEY" => Some("one".to_string()),
        "X_3_API_KEY" => Some("three".into()),
        "X_5_API_KEY" => Some(String::new()),
        _ => None,
    };
    assert_eq!(keys("X_API_KEY", env), ["one", "three"]);
}

/// The variables are this test's own, since others run beside it.
#[test]
fn keys_are_added_put_in_order_and_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("env");
    std::fs::write(
        &path,
        "# mine\nexport OTHER=\"x\"\nexport KEYTEST_API_KEY=\"k-one\"\n",
    )
    .unwrap();
    std::env::set_var("KEYTEST_API_KEY", "k-one");
    let var = "KEYTEST_API_KEY";
    let now = || keys(var, |name| std::env::var(name).ok());

    let add = |key| add_key(&path, var, key).unwrap();
    assert_eq!((add("k-two").number, add("k-three").total), (2, 3));
    let again = add("k-two");
    assert_eq!((again.number, again.total, again.renewed), (2, 3, true));
    assert!(add_key(&path, var, "  ").is_err(), "an empty key");
    make_key_first(&path, var, 3, "Test").unwrap();
    assert_eq!(now(), ["k-three", "k-one", "k-two"]);
    remove_key(&path, var, 3, "Test").unwrap();
    assert_eq!(now(), ["k-three", "k-one"]);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("# mine\nexport OTHER=\"x\"\n"), "{text}");
    assert_eq!(text.matches("KEYTEST").count(), 2, "{text}");

    assert!(remove_further_keys(&path, var).unwrap());
    assert!(!remove_further_keys(&path, var).unwrap());
    assert_eq!(now(), ["k-three"]);
    std::env::remove_var(var);
}

/// Another window added a key and put it first, which this one has not read.
#[test]
fn a_window_that_missed_a_change_loses_no_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("env");
    let var = "STALETEST_API_KEY";
    let file = "export STALETEST_API_KEY=\"k-two\"\nexport STALETEST_2_API_KEY=\"k-one\"\n";
    std::fs::write(&path, file).unwrap();
    std::env::set_var(var, "k-one");
    assert_eq!(keys_with(&path, var), ["k-one", "k-two"]);
    let added = add_key(&path, var, "k-three").unwrap();
    assert_eq!(added.total, 3);
    make_key_first(&path, var, added.number, "Test").unwrap();
    let saved = saved_keys(&path, var).into_iter().map(|(_, key)| key);
    assert_eq!(saved.collect::<Vec<_>>().len(), 3);
    assert_eq!(keys_with(&path, var)[0], "k-three");
    (1..=3).for_each(|n| std::env::remove_var(key_var(var, n)));
    assert!(!dir.path().join("env.lock").exists());
}

#[test]
fn with_one_left_a_plain_sign_in_takes_its_place() {
    let (_dir, store) = store();
    store.sign_in(&sign_in("a", "first", 1), None).unwrap();
    store.add(&sign_in("b", "second", 1), None).unwrap();
    store.remove(1).unwrap();
    assert!(!store.dir.join("openai.json").exists());
    let saved = store.sign_in(&sign_in("c", "third", 1), None).unwrap();
    assert_eq!((saved.number, saved.total), (1, 1));
    assert!(store.dir.join("openai.json").exists());
    assert_eq!(labels(&store), ["th\u{2026}d@example.com (plus)"]);
}

#[test]
fn a_key_of_the_shell_is_not_moved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("env");
    std::fs::write(&path, "export SHELLTEST_2_API_KEY=\"k-saved\"\n").unwrap();
    std::env::set_var("SHELLTEST_API_KEY", "k-shell");
    std::env::set_var("SHELLTEST_2_API_KEY", "k-saved");
    let err = make_key_first(&path, "SHELLTEST_API_KEY", 2, "Test").unwrap_err();
    assert!(err.to_string().contains("set in your shell"), "{err}");
    assert!(!err.to_string().contains("k-s"), "{err}");
    std::env::remove_var("SHELLTEST_2_API_KEY");
    std::env::remove_var("SHELLTEST_API_KEY");
}

#[test]
fn the_list_says_which_one_is_in_use() {
    let accounts: Vec<(String, String)> = ["a", "b", "c"]
        .map(|id| (id.to_string(), format!("label {id}")))
        .into();
    let states = |marks: &Marks, last| -> Vec<String> {
        let rows = rows_of(CHATGPT, Kind::SignIn, &accounts, marks, last);
        rows.into_iter().map(|row| row.state).collect()
    };
    let mut marks = Marks::default();
    assert_eq!(states(&marks, None), ["in use", "ready", "ready"]);
    // A run that began on the second one goes on with it.
    assert_eq!(states(&marks, Some("b")), ["ready", "in use", "ready"]);
    marks
        .marks
        .push(Mark::new(CHATGPT, "b", "m", Why::SignIn, None, 0));
    let states = states(&marks, Some("b"));
    assert_eq!(states[0], "in use");
    assert!(states[1].contains("not accepted"), "{states:?}");
}

#[test]
fn the_line_about_a_move_names_both() {
    let mark = Mark::new(CHATGPT, "a", "m", Why::UsedUp, None, 0);
    assert_eq!(
        moved_line(CHATGPT, Kind::SignIn, 2, Some((1, &mark))),
        "ChatGPT: sign-in 1 is used up, going on with sign-in 2"
    );
    assert_eq!(
        moved_line("groq", Kind::Key, 1, None),
        "Groq: going on with key 1"
    );
    assert_eq!(mask_email("ab@x.io"), "a\u{2026}@x.io");
    assert_eq!(mask_email("jacob.long@x.io"), "ja\u{2026}ng@x.io");
}
