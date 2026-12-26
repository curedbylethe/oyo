#![cfg(unix)]

use rusqlite::Connection;
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct Review {
    dir: PathBuf,
    base: String,
    head: String,
}

impl Drop for Review {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Review {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut review = Self {
            dir: std::env::temp_dir()
                .join(format!("oyo-publication-{}-{number}", std::process::id())),
            base: String::new(),
            head: String::new(),
        };
        fs::create_dir_all(review.dir.join("config/oyo")).unwrap();
        fs::write(review.dir.join("config/oyo/config.toml"), "").unwrap();
        review.git(&["init", "-qb", "main"]);
        fs::write(review.dir.join("file.txt"), "base\n").unwrap();
        review.git(&["add", "file.txt"]);
        review.git(&["commit", "-qm", "base"]);
        review.base = review.git(&["rev-parse", "HEAD"]);
        review.git(&["checkout", "-qb", "feature"]);
        fs::write(review.dir.join("file.txt"), "feature\n").unwrap();
        review.git(&["commit", "-qam", "feature"]);
        review.head = review.git(&["rev-parse", "HEAD"]);
        review.git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/owner/repo.git",
        ]);
        let gh = review.dir.join("gh");
        fs::write(
            &gh,
            r#"#!/bin/sh
set -eu
comment() {
    printf '{"id":%s,"body":"%s","path":"file.txt","line":1,"side":"RIGHT","commit_id":"%s","user":{"login":"me"},"created_at":"2025-01-01T00:00:00Z","updated_at":"2025-01-01T00:00:00Z"}' "$1" "$2" "$TEST_HEAD"
}
wait_for_finish() {
    for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
        [ -f finish ] && break
        sleep 1
    done
}
case "$*" in
    "pr view "*author,reviewRequests,reviews) echo '{}' ;;
    "pr view "*)
        printf '{"number":%s,"title":"Test","url":"https://github.com/owner/repo/pull/%s","baseRefName":"main","headRefName":"feature","baseRefOid":"%s","headRefOid":"%s"}\n' "$TEST_PR" "$TEST_PR" "$TEST_BASE" "$TEST_HEAD"
        ;;
    "api user "*)
        if [ "${TEST_WAIT_FOR_USER:-}" = yes ]; then
            touch waiting_user
            wait_for_finish
        fi
        echo '{"login":"me"}'
        ;;
    "api repos/owner/repo "*) echo '{"full_name":"owner/repo"}' ;;
    "api graphql "*)
        echo '{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[{"id":"T","isResolved":false,"comments":{"nodes":[{"fullDatabaseId":44}],"pageInfo":{"hasNextPage":false}}},{"id":"Root","isResolved":false,"comments":{"nodes":[{"fullDatabaseId":99}],"pageInfo":{"hasNextPage":false}}}],"pageInfo":{"hasNextPage":false}}}}}}'
        ;;
    "api repos/owner/repo/pulls/"*"/comments --paginate"*)
        printf '['
        comment 44 parent
        if [ -f expose_post ]; then
            printf ','
            comment 99 draft
        fi
        printf ']\n'
        ;;
    "api repos/owner/repo/"*" --paginate"*) echo '[]' ;;
    "api --hostname github.com -X POST "*)
        body=$(cat)
        case "$body" in
            *'"body":"reject"'*) echo 'gh: Invalid input (HTTP 422)' >&2; exit 1 ;;
        esac
        printf '%s\n' "$*" >> posts
        case "$body" in
            *'"body":"uncertain"'*) echo 'gh: connection lost' >&2; exit 1 ;;
        esac
        case "$body" in
            *'"body":"'"${TEST_SLOW_BODY:-}"'"'*)
                wait_for_finish
                ;;
        esac
        case "$body" in
            *'"body":"blocker"'*) comment 98 blocker ;;
            *) comment 99 posted ;;
        esac
        ;;
    "api --hostname github.com -X PATCH "*)
        cat >> patches
        comment 99 patched
        ;;
    *) echo "Unexpected gh arguments: $*" >&2; exit 1 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(gh, fs::Permissions::from_mode(0o755)).unwrap();
        review
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(&self.dir)
            .args([
                "-c",
                "user.name=Review Test",
                "-c",
                "user.email=review@example.test",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn command(&self, pr: u64, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_oy"));
        let path = std::env::join_paths(
            std::iter::once(self.dir.clone())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        command
            .current_dir(&self.dir)
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .env("PATH", path)
            .env("TEST_BASE", &self.base)
            .env("TEST_HEAD", &self.head)
            .env("TEST_PR", pr.to_string())
            .args([
                "--review-dir",
                self.dir.join("reviews").to_str().unwrap(),
                "review",
            ])
            .args(args)
            .arg("--json");
        if !args.contains(&"-t") {
            command.args(["-t", "main..feature"]);
        }
        command
    }

    fn start_delayed(&self, action: &str, env_var: &str, value: &str, marker: &str) -> Child {
        let child = self
            .command(7, &[action])
            .env(env_var, value)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let marker = self.dir.join(marker);
        while !marker.is_file() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            marker.is_file(),
            "The first {action} never reached its pause point"
        );
        child
    }

    fn finish_delayed(&self, child: Child) -> Value {
        fs::write(self.dir.join("finish"), "").unwrap();
        Self::json(child.wait_with_output().unwrap())
    }

    fn json(output: Output) -> Value {
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn push(&self, pr: &str) -> Value {
        Self::json(
            self.command(pr.parse().unwrap(), &["push", "--pr", pr])
                .output()
                .unwrap(),
        )
    }

    fn add(&self, body: &str) {
        Self::json(
            self.command(
                7,
                &[
                    "comment",
                    "new",
                    "--file",
                    "file.txt",
                    "--new-line",
                    "1",
                    "--body",
                    body,
                ],
            )
            .output()
            .unwrap(),
        );
    }

    fn posts(&self) -> String {
        fs::read_to_string(self.dir.join("posts")).unwrap_or_default()
    }

    fn db_path(&self) -> PathBuf {
        fs::read_dir(self.dir.join("reviews"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path().join("review.db"))
            .find(|path| path.is_file())
            .unwrap()
    }

    fn set_save_failure(&self, fail: bool) {
        Connection::open(self.db_path())
            .unwrap()
            .execute_batch(if fail {
                "CREATE TRIGGER fault BEFORE INSERT ON comments BEGIN SELECT RAISE(ABORT, 'disk fault'); END;"
            } else {
                "DROP TRIGGER fault;"
            })
            .unwrap();
    }
}

#[test]
fn shared_journal_recovers_inherited_draft_and_scopes_claims_by_review() {
    let review = Review::new();
    review.add("draft");
    review.set_save_failure(true);
    let first = review.push("7");
    assert_eq!(first["created"], 1, "{first}");
    let other = review.push("8");
    assert_eq!(other["created"], 1, "{other}");
    review.set_save_failure(false);
    assert_eq!(review.push("7")["created"], 0);
    assert_eq!(review.push("8")["created"], 0);
    let posts = review.posts();
    assert_eq!(posts.lines().count(), 2);
    assert!(posts.contains("/pulls/7/comments"), "{posts}");
    assert!(posts.contains("/pulls/8/comments"), "{posts}");
}

#[test]
fn pull_replays_receipt_before_importing_the_published_comment() {
    let review = Review::new();
    review.add("draft");
    review.set_save_failure(true);
    assert_eq!(review.push("7")["created"], 1);
    review.set_save_failure(false);
    fs::write(review.dir.join("expose_post"), "").unwrap();

    let pulled = Review::json(review.command(7, &["pull", "--pr", "7"]).output().unwrap());
    assert_eq!(pulled["pulled"], 2, "{pulled}");
    assert_eq!(review.push("7")["created"], 0);
    assert_eq!(review.posts().lines().count(), 1);
    let db = Connection::open(review.db_path()).unwrap();
    let count: u64 = db
        .query_row(
            "SELECT count(*) FROM comments
             WHERE review_key = ?1 AND json_extract(comment_json, '$.provider.commentId') = '99'",
            [pulled["reviewKey"].as_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn pull_cannot_import_a_post_during_its_publication_window() {
    let review = Review::new();
    review.add("draft");
    let push = review.start_delayed("push", "TEST_SLOW_BODY", "draft", "posts");
    fs::write(review.dir.join("expose_post"), "").unwrap();
    let concurrent_pull = review.command(7, &["pull", "--pr", "7"]).output().unwrap();
    let pushed = review.finish_delayed(push);
    assert_eq!(pushed["created"], 1, "{pushed}");
    assert!(!concurrent_pull.status.success(), "{concurrent_pull:?}");
    assert!(
        String::from_utf8_lossy(&concurrent_pull.stderr).contains("still running for this review")
    );

    let pulled = Review::json(review.command(7, &["pull", "--pr", "7"]).output().unwrap());
    assert_eq!(pulled["pulled"], 2, "{pulled}");
    let db = Connection::open(review.db_path()).unwrap();
    let count: u64 = db
        .query_row(
            "SELECT count(*) FROM comments
             WHERE review_key = ?1 AND json_extract(comment_json, '$.provider.commentId') = '99'",
            [pulled["reviewKey"].as_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn overlapping_pushes_post_once() {
    let review = Review::new();
    review.add("draft");
    let first = review.start_delayed("push", "TEST_SLOW_BODY", "draft", "posts");
    let second = Review::json(review.command(7, &["push"]).output().unwrap());
    let first = review.finish_delayed(first);
    assert_eq!(first["created"], 1);
    assert_eq!(second["created"], 0);
    assert!(second["warnings"].to_string().contains("uncertain"));
    assert_eq!(review.posts().lines().count(), 1);
}

#[test]
fn older_push_cannot_overwrite_a_newer_publication_receipt() {
    let review = Review::new();
    review.add("blocker");
    review.add("old");
    let first = review.start_delayed("push", "TEST_SLOW_BODY", "blocker", "posts");
    Review::json(
        review
            .command(7, &["comment", "edit", "2", "--body", "new"])
            .output()
            .unwrap(),
    );
    let second = review.push("7");
    let first = review.finish_delayed(first);

    assert_eq!(second["created"], 1, "{second}");
    assert_eq!(first["created"], 1, "{first}");
    assert!(first["warnings"]
        .to_string()
        .contains("changed during this push"));
    assert_eq!(review.posts().lines().count(), 2);
    assert!(!review.dir.join("patches").exists());
}

#[test]
fn initial_replay_cannot_publish_from_an_outdated_worker_snapshot() {
    let review = Review::new();
    review.add("old");
    let first = review.start_delayed("push", "TEST_WAIT_FOR_USER", "yes", "waiting_user");
    Review::json(
        review
            .command(7, &["comment", "edit", "1", "--body", "new"])
            .output()
            .unwrap(),
    );
    let second = review.push("7");
    let first = review.finish_delayed(first);

    assert_eq!(second["created"], 1, "{second}");
    assert_eq!(first["updated"], 0, "{first}");
    assert!(first["warnings"]
        .to_string()
        .contains("changed during this push"));
    assert_eq!(review.posts().lines().count(), 1);
    assert!(!review.dir.join("patches").exists());
}

#[test]
fn replay_rechecks_draft_after_an_earlier_provider_request() {
    let review = Review::new();
    review.add("reject");
    review.add("original");
    review.set_save_failure(true);
    assert_eq!(review.push("7")["created"], 1);
    review.set_save_failure(false);
    for (id, body) in [("1", "blocker"), ("2", "old")] {
        Review::json(
            review
                .command(7, &["comment", "edit", id, "--body", body])
                .output()
                .unwrap(),
        );
    }
    fs::remove_file(review.dir.join("posts")).unwrap();
    let first = review.start_delayed("push", "TEST_SLOW_BODY", "blocker", "posts");
    Review::json(
        review
            .command(7, &["comment", "edit", "2", "--body", "new"])
            .output()
            .unwrap(),
    );
    let second = review.push("7");
    let first = review.finish_delayed(first);

    assert_eq!(second["updated"], 1, "{second}");
    assert_eq!(first["updated"], 0, "{first}");
    assert!(first["warnings"]
        .to_string()
        .contains("changed during this push"));
    let patches = fs::read_to_string(review.dir.join("patches")).unwrap();
    assert_eq!(patches, r#"{"body":"new"}"#);
}

#[test]
fn blocked_outcome_is_not_reposted_and_rejection_can_be_corrected() {
    let review = Review::new();
    review.add("uncertain");
    assert_eq!(review.push("7")["created"], 0);
    assert!(review.push("7")["warnings"]
        .to_string()
        .contains("uncertain"));
    assert_eq!(review.posts().lines().count(), 1);

    let review = Review::new();
    review.add("reject");
    let result = review.push("7");
    assert!(
        result["warnings"].to_string().contains("HTTP 422"),
        "{result}"
    );
    Review::json(
        review
            .command(7, &["comment", "edit", "1", "--body", "corrected"])
            .output()
            .unwrap(),
    );
    assert_eq!(review.push("7")["created"], 1);
    assert_eq!(review.posts().lines().count(), 1);
}

fn add_pr_reply(review: &Review, pulled: &Value) {
    let reply = Review::json(
        review
            .command(7, &["comment", "reply", "1", "--body", "draft"])
            .output()
            .unwrap(),
    );
    // The range and PR each have a saved review. Place the draft in the PR
    // review so this case exercises reply recovery independently of inheritance.
    let db = Connection::open(review.db_path()).unwrap();
    let moved = db
        .execute(
            "UPDATE comments SET review_key = ?1 WHERE review_key = ?2 AND id = ?3",
            rusqlite::params![
                pulled["reviewKey"].as_str().unwrap(),
                reply["reviewKey"].as_str().unwrap(),
                reply["changedComments"][0].as_u64().unwrap(),
            ],
        )
        .unwrap();
    assert_eq!(moved, 1, "{reply}");
}

#[test]
fn pull_started_before_a_reply_was_saved_reuses_its_publication() {
    let review = Review::new();
    let initial = Review::json(review.command(7, &["pull", "--pr", "7"]).output().unwrap());
    let pull = review.start_delayed("pull", "TEST_WAIT_FOR_USER", "yes", "waiting_user");
    add_pr_reply(&review, &initial);
    assert_eq!(review.push("7")["created"], 1);
    fs::write(review.dir.join("expose_post"), "").unwrap();
    let pulled = review.finish_delayed(pull);
    assert_eq!(pulled["reviewKey"], initial["reviewKey"]);
    assert_eq!(pulled["pulled"], 2, "{pulled}");
    assert_eq!(review.posts().lines().count(), 1);
    let db = Connection::open(review.db_path()).unwrap();
    let count: u64 = db
        .query_row(
            "SELECT count(*) FROM comments WHERE review_key = ?1
         AND json_extract(comment_json, '$.provider.commentId') = '99'",
            [initial["reviewKey"].as_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn legacy_reply_receipt_restores_thread_metadata() {
    let review = Review::new();
    let pulled = Review::json(review.command(7, &["pull", "--pr", "7"]).output().unwrap());
    assert_eq!(pulled["pulled"], 1, "{pulled}");
    add_pr_reply(&review, &pulled);
    review.set_save_failure(true);
    let pushed = review.push("7");
    assert_eq!(pushed["created"], 1, "{pushed}");
    review.set_save_failure(false);

    let journal = Connection::open(review.db_path().with_file_name("provider-sync.db")).unwrap();
    let receipt: String = journal
        .query_row("SELECT receipt FROM mutations", [], |row| row.get(0))
        .unwrap();
    let receipt: Value = serde_json::from_str(&receipt).unwrap();
    assert_eq!(receipt["threadId"], "T");
    assert_eq!(receipt["threadResolved"], false);
    journal.execute(
        "UPDATE mutations SET receipt = json_remove(receipt, '$.inReplyToId', '$.threadId', '$.threadResolved')",
        [],
    ).unwrap();

    assert_eq!(review.push("7")["created"], 0);
    assert_eq!(review.posts().lines().count(), 1);
    let db = Connection::open(review.db_path()).unwrap();
    let reply: String = db.query_row(
        "SELECT comment_json FROM comments WHERE json_extract(comment_json, '$.provider.commentId') = '99'",
        [],
        |row| row.get(0),
    ).unwrap();
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["provider"]["inReplyToId"], "44");
    assert_eq!(reply["provider"]["threadId"], "T");
    assert_eq!(reply["provider"]["threadResolved"], false);
}

#[test]
fn recovered_root_keeps_local_resolution_until_pull_discovers_the_thread() {
    let review = Review::new();
    review.add("draft");
    review.set_save_failure(true);
    assert_eq!(review.push("7")["created"], 1);
    review.set_save_failure(false);
    Review::json(
        review
            .command(7, &["comment", "resolve", "1"])
            .output()
            .unwrap(),
    );
    assert_eq!(review.push("7")["created"], 0);
    fs::write(review.dir.join("expose_post"), "").unwrap();
    let pulled = Review::json(review.command(7, &["pull", "--pr", "7"]).output().unwrap());
    let db = Connection::open(review.db_path()).unwrap();
    let root: String = db
        .query_row(
            "SELECT comment_json FROM comments WHERE review_key = ?1
         AND json_extract(comment_json, '$.provider.commentId') = '99'",
            [pulled["reviewKey"].as_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    let root: Value = serde_json::from_str(&root).unwrap();
    assert_eq!(root["provider"]["threadId"], "Root");
    assert_eq!(root["resolved"], true, "{root}");
    assert_eq!(root["provider"]["resolvedDirty"], true);
    assert_eq!(review.push("7")["threadsUpdated"], 1);
    assert_eq!(review.push("7")["threadsUpdated"], 0);
    assert_eq!(review.posts().lines().count(), 1);
}
