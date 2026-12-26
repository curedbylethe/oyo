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
        [ -f "${1:-finish}" ] && break
        sleep 1
    done
}
case "$*" in
    "pr view "*author,reviewRequests,reviews) echo '{}' ;;
    "pr view "*)
        printf '{"number":%s,"title":"Test","url":"https://github.com/owner/repo/pull/%s","baseRefName":"main","headRefName":"feature","baseRefOid":"%s","headRefOid":"%s"}\n' "$TEST_PR" "$TEST_PR" "$TEST_BASE" "$TEST_HEAD"
        ;;
    "api user "*)
        case "${TEST_WAIT_FOR_USER:-}" in
            yes) touch waiting_user; wait_for_finish ;;
            separate) touch waiting_user; wait_for_finish release_user ;;
        esac
        echo '{"login":"me"}'
        ;;
    "api --hostname github.com repos/owner/repo/pulls/7/files?"*)
        echo '[{"filename":"file.txt","status":"modified","additions":1,"deletions":1}]'
        ;;
    "api --hostname github.com repos/owner/repo/pulls/7")
        printf '{"number":7,"changed_files":1,"base":{"sha":"%s","repo":{"full_name":"owner/repo"}},"head":{"sha":"%s","repo":{"full_name":"owner/repo"}}}\n' "$TEST_BASE" "$TEST_HEAD"
        ;;
    "api --hostname github.com repos/owner/repo/compare/"*)
        printf '{"merge_base_commit":{"sha":"%s"}}\n' "$TEST_BASE"
        ;;
    "api --hostname github.com repos/owner/repo/git/trees/"*)
        case "$*" in *"$TEST_BASE"*) revision=$TEST_BASE ;; *) revision=$TEST_HEAD ;; esac
        blob=$(git rev-parse "$revision:file.txt")
        printf '{"tree":[{"path":"file.txt","type":"blob","sha":"%s"}]}\n' "$blob"
        ;;
    "api --hostname github.com repos/owner/repo/git/blobs/"*)
        blob=${4##*/}
        content=$(git cat-file blob "$blob" | base64 | tr -d '\n')
        size=$(git cat-file -s "$blob")
        printf '{"sha":"%s","size":%s,"encoding":"base64","content":"%s"}\n' "$blob" "$size" "$content"
        ;;
    "api repos/owner/repo "*) echo '{"full_name":"owner/repo"}' ;;
    "api graphql "*"mutation("*)
        printf '%s\n' "$*" >> thread_writes
        thread=
        for argument do
            case "$argument" in threadId=*) thread=${argument#threadId=} ;; esac
        done
        printf '{"data":{"resolveReviewThread":{"thread":{"id":"%s","isResolved":true}}}}\n' "$thread"
        ;;
    "api graphql "*)
        echo '{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[{"id":"T","isResolved":false,"comments":{"nodes":[{"fullDatabaseId":44}],"pageInfo":{"hasNextPage":false}}},{"id":"Root","isResolved":false,"comments":{"nodes":[{"fullDatabaseId":99}],"pageInfo":{"hasNextPage":false}}}],"pageInfo":{"hasNextPage":false}}}}}}'
        ;;
    "api repos/owner/repo/pulls/"*"/comments --paginate"*)
        if [ "${TEST_EMPTY_PULL:-}" = yes ]; then
            echo '[]'
            exit 0
        fi
        printf '['
        comment 44 parent
        if [ -f expose_post ]; then
            printf ','
            comment 99 draft
        fi
        if [ -f expose_sibling ]; then
            printf ','
            comment 100 sibling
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
    "api --hostname github.com -X DELETE "*)
        if [ -f deletes ]; then
            printf '%s\n' "$*" >> deletes
            echo 'gh: Not found (HTTP 404)' >&2
            exit 1
        fi
        printf '%s\n' "$*" >> deletes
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
            .env("GH_TOKEN", "test-token")
            .arg("--remote-full")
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
        self.wait_for_marker(marker);
        child
    }

    fn wait_for_marker(&self, marker: &str) {
        let deadline = Instant::now() + Duration::from_secs(15);
        let marker = self.dir.join(marker);
        while !marker.is_file() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            marker.is_file(),
            "The command did not reach {}",
            marker.display()
        );
    }

    fn finish_delayed(&self, child: Child) -> Value {
        fs::write(self.dir.join("finish"), "").unwrap();
        Self::push_json(child.wait_with_output().unwrap())
    }

    fn json(output: Output) -> Value {
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn push_json(output: Output) -> Value {
        let value: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{error}: {output:?}"));
        assert_eq!(
            output.status.success(),
            value["ok"].as_bool().unwrap(),
            "{output:?}"
        );
        value
    }

    fn push(&self, pr: &str) -> Value {
        Self::push_json(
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
    assert_eq!(first["ok"], false);
    assert_eq!(first["changedComments"], serde_json::json!([]));
    let failure = first["errors"].to_string();
    assert!(
        failure.contains("Provider accepted create for comment 1 (provider ID 99)"),
        "{failure}"
    );
    assert!(
        failure.contains("saving the review receipt failed") && failure.contains("disk fault"),
        "{failure}"
    );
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
    let second = Review::push_json(review.command(7, &["push"]).output().unwrap());
    let first = review.finish_delayed(first);
    assert_eq!(first["created"], 1);
    assert_eq!(second["created"], 0);
    assert_eq!(second["ok"], false);
    assert!(second["errors"]
        .to_string()
        .contains("Uncertain publication"));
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
    assert!(first["errors"]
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
    // Recovery has already saved the PR review. Edit its row while the first
    // worker is posting the sibling, as another PR session could.
    let db = Connection::open(review.db_path()).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE comments SET comment_json = json_set(comment_json, '$.body', 'new')
             WHERE review_key LIKE 'pr:%' AND id = 2",
            [],
        )
        .unwrap(),
        1
    );
    let second = review.push("7");
    let first = review.finish_delayed(first);

    assert_eq!(second["updated"], 1, "{second}");
    assert_eq!(first["updated"], 0, "{first}");
    assert!(first["errors"]
        .to_string()
        .contains("changed during this push"));
    let patches = fs::read_to_string(review.dir.join("patches")).unwrap();
    assert_eq!(patches, r#"{"body":"new"}"#);
}

#[test]
fn replay_rechecks_an_edit_discovered_during_receipt_save() {
    let review = Review::new();
    review.add("reject");
    review.add("original");
    let pulled = Review::json(review.command(7, &["pull", "--pr", "7"]).output().unwrap());
    review.set_save_failure(true);
    assert_eq!(review.push("7")["created"], 1);
    review.set_save_failure(false);
    fs::remove_file(review.dir.join("posts")).unwrap();

    let db = Connection::open(review.db_path()).unwrap();
    let review_key = pulled["reviewKey"].as_str().unwrap();
    let edit = |old: &str, new: &str| {
        assert_eq!(
            db.execute(
                "UPDATE comments SET comment_json = json_set(comment_json, '$.body', ?1)
             WHERE review_key = ?2 AND json_extract(comment_json, '$.body') = ?3",
                rusqlite::params![new, review_key, old],
            )
            .unwrap(),
            1
        );
    };
    edit("reject", "blocker");
    let first = review
        .command(7, &["push", "--pr", "7"])
        .env("TEST_WAIT_FOR_USER", "separate")
        .env("TEST_SLOW_BODY", "blocker")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    review.wait_for_marker("waiting_user");
    edit("original", "reconciled");
    fs::write(review.dir.join("release_user"), "").unwrap();
    review.wait_for_marker("posts");
    edit("reconciled", "newest");
    let second = review.push("7");
    let first = review.finish_delayed(first);

    assert_eq!(second["updated"], 1, "{second}");
    assert_eq!(first["updated"], 0, "{first}");
    assert!(
        first["errors"]
            .to_string()
            .contains("changed during this push"),
        "{first}"
    );
    assert_eq!(
        fs::read_to_string(review.dir.join("patches")).unwrap(),
        r#"{"body":"newest"}"#
    );
}

#[test]
fn blocked_outcome_is_not_reposted_and_rejection_can_be_corrected() {
    let review = Review::new();
    review.add("uncertain");
    assert_eq!(review.push("7")["created"], 0);
    let uncertain = review.push("7");
    assert_eq!(uncertain["ok"], false);
    assert!(uncertain["errors"]
        .to_string()
        .contains("Uncertain publication"));
    assert_eq!(review.posts().lines().count(), 1);

    let review = Review::new();
    review.add("reject");
    let result = review.push("7");
    assert!(
        result["errors"]
            .to_string()
            .contains("Provider rejected create comment 1")
            && result["errors"].to_string().contains("HTTP 422"),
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

#[test]
fn failed_recovery_stops_new_provider_writes() {
    let review = Review::new();
    review.add("draft");
    review.add("blocker");
    let db = Connection::open(review.db_path()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fault BEFORE INSERT ON comments
         WHEN json_extract(NEW.comment_json, '$.provider.commentId') = '99'
         BEGIN SELECT RAISE(ABORT, 'disk fault'); END;",
    )
    .unwrap();
    let first = review.push("7");
    assert_eq!(first["ok"], false, "{first}");
    assert_eq!(first["created"], 2, "{first}");
    assert_eq!(first["changedComments"], serde_json::json!([2]), "{first}");
    review.add("new");
    assert_eq!(db.execute(
        "UPDATE comments SET review_key = ?1 WHERE json_extract(comment_json, '$.body') = 'new'",
        [first["reviewKey"].as_str().unwrap()],
    ).unwrap(), 1);
    let blocked = review.push("7");
    assert_eq!(blocked["ok"], false, "{blocked}");
    assert!(
        blocked["errors"]
            .to_string()
            .contains("saving the recovered receipt failed"),
        "{blocked}"
    );
    assert_eq!(review.posts().lines().count(), 2);

    db.execute_batch("DROP TRIGGER fault").unwrap();
    let recovered = review.push("7");
    assert_eq!(recovered["ok"], true, "{recovered}");
    assert_eq!(recovered["created"], 1, "{recovered}");
    assert_eq!(review.posts().lines().count(), 3);
}

#[test]
fn url_push_reports_accepted_receipt_save_failure_and_recovers_it() {
    let review = Review::new();
    let url = "https://github.com/owner/repo/pull/7";
    Review::json(
        review
            .command(
                7,
                &[
                    "comment",
                    "new",
                    "--file",
                    "file.txt",
                    "--new-line",
                    "1",
                    "--body",
                    "draft",
                    "-t",
                    url,
                ],
            )
            .output()
            .unwrap(),
    );
    review.set_save_failure(true);
    let push = || Review::push_json(review.command(7, &["push", "-t", url]).output().unwrap());
    let first = push();
    assert_eq!(first["ok"], false, "{first}");
    assert_eq!(first["created"], 1, "{first}");
    assert!(
        first["errors"]
            .to_string()
            .contains("saving the review receipt failed"),
        "{first}"
    );
    let failed_recovery = push();
    assert_eq!(failed_recovery["ok"], false, "{failed_recovery}");
    assert!(
        failed_recovery["errors"]
            .to_string()
            .contains("saving the recovered receipt failed"),
        "{failed_recovery}"
    );
    review.set_save_failure(false);
    let recovered = push();
    assert_eq!(recovered["ok"], true, "{recovered}");
    assert_eq!(recovered["created"], 0, "{recovered}");
    assert_eq!(review.posts().lines().count(), 1);
}

#[test]
fn journal_write_failure_reports_confirmed_acceptance() {
    let review = Review::new();
    review.add("draft");
    let db = Connection::open(review.db_path().with_file_name("provider-sync.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE mutations (operation_key TEXT PRIMARY KEY, submitted TEXT NOT NULL, receipt TEXT);
         CREATE TRIGGER fault BEFORE UPDATE ON mutations
         BEGIN SELECT RAISE(ABORT, 'journal fault'); END;"
    ).unwrap();
    let pushed = review.push("7");
    assert_eq!(pushed["ok"], false, "{pushed}");
    assert_eq!(pushed["created"], 1, "{pushed}");
    assert_eq!(
        pushed["changedComments"],
        serde_json::json!([1]),
        "{pushed}"
    );
    let failure = pushed["errors"].to_string();
    assert!(
        failure.contains("Provider accepted create for comment 1 (provider ID 99)"),
        "{failure}"
    );
    assert!(
        failure.contains("saving the publication journal receipt failed")
            && failure.contains("journal fault"),
        "{failure}"
    );
    assert_eq!(review.push("7")["created"], 0);
    assert_eq!(review.posts().lines().count(), 1);
}

#[test]
fn mixed_acceptance_and_rejection_keep_successful_receipt() {
    let review = Review::new();
    review.add("draft");
    review.add("reject");
    let pushed = review.push("7");
    assert_eq!(pushed["ok"], false, "{pushed}");
    assert_eq!(pushed["created"], 1, "{pushed}");
    assert_eq!(
        pushed["changedComments"],
        serde_json::json!([1]),
        "{pushed}"
    );
    assert_eq!(pushed["warnings"], serde_json::json!([]));
    assert!(
        pushed["errors"]
            .to_string()
            .contains("Provider rejected create comment 2"),
        "{pushed}"
    );
    let next = review.push("7");
    assert_eq!(next["ok"], false, "{next}");
    assert_eq!(next["created"], 0, "{next}");
    assert_eq!(next["changedComments"], serde_json::json!([]), "{next}");
    assert_eq!(review.posts().lines().count(), 1);
}

#[test]
fn accepted_delete_keeps_the_tombstone_and_clears_its_pending_state() {
    let review = Review::new();
    review.add("draft");
    assert_eq!(review.push("7")["created"], 1);
    let db = Connection::open(review.db_path()).unwrap();
    db.execute_batch(
        "UPDATE comments
         SET comment_json = json_set(comment_json, '$.deleted', json('true'), '$.provider.syncState', 'deleted')
         WHERE review_key LIKE 'pr:%';
         CREATE TRIGGER fault BEFORE UPDATE ON comments
         WHEN json_extract(NEW.comment_json, '$.deleted') = 1
              AND json_extract(NEW.comment_json, '$.provider.syncState') = 'clean'
         BEGIN SELECT RAISE(ABORT, 'delete receipt fault'); END;"
    ).unwrap();
    let failed = review.push("7");
    assert_eq!(failed["ok"], false, "{failed}");
    assert_eq!(failed["deleted"], 1, "{failed}");
    assert_eq!(failed["changedComments"], serde_json::json!([]), "{failed}");
    assert!(
        failed["errors"]
            .to_string()
            .contains("Provider accepted delete for comment 1"),
        "{failed}"
    );
    db.execute_batch("DROP TRIGGER fault").unwrap();

    let retried = review.push("7");
    assert_eq!(retried["ok"], true, "{retried}");
    assert_eq!(retried["deleted"], 1, "{retried}");
    assert_eq!(
        retried["changedComments"],
        serde_json::json!([1]),
        "{retried}"
    );
    let tombstone: String = db
        .query_row(
            "SELECT comment_json FROM comments WHERE review_key LIKE 'pr:%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let tombstone: Value = serde_json::from_str(&tombstone).unwrap();
    assert_eq!(tombstone["deleted"], true);
    assert_eq!(tombstone["provider"]["syncState"], "clean");

    let done = review.push("7");
    assert_eq!(done["deleted"], 0, "{done}");
    assert_eq!(done["changedComments"], serde_json::json!([]), "{done}");
    assert_eq!(
        fs::read_to_string(review.dir.join("deletes"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn pull_save_failure_keeps_committed_siblings_and_retries_without_duplicates() {
    for target in ["main..feature", "https://github.com/owner/repo/pull/7"] {
        let review = Review::new();
        let pull = || review.command(7, &["pull", "-t", target]).output().unwrap();
        Review::json(pull());
        let db = Connection::open(review.db_path()).unwrap();
        db.execute_batch(
            "UPDATE comments SET comment_json = json_set(comment_json,
                 '$.body', 'local edit', '$.resolved', json('true'),
                 '$.provider.syncState', 'dirty', '$.provider.resolvedDirty', json('true'));
             INSERT INTO comments SELECT review_key, 50, 'unreadable', updated_at FROM comments;
             CREATE TRIGGER fault BEFORE INSERT ON comments
             WHEN json_extract(NEW.comment_json, '$.provider.commentId') = '100'
             BEGIN SELECT RAISE(ABORT, 'sibling save fault'); END;",
        )
        .unwrap();
        fs::write(review.dir.join("expose_post"), "").unwrap();
        fs::write(review.dir.join("expose_sibling"), "").unwrap();

        let failed = pull();
        assert!(!failed.status.success(), "{target}: {failed:?}");
        let failure = Review::push_json(failed);
        assert!(
            failure["errors"].to_string().contains("sibling save fault"),
            "{failure}"
        );
        assert!(failure.get("pulled").is_none(), "{failure}");

        let saved = || {
            db.prepare("SELECT comment_json FROM comments ORDER BY id")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let partial = saved();
        assert_eq!(partial.len(), 3, "{partial:?}");
        assert!(partial
            .iter()
            .any(|row| row.contains(r#""commentId":"99""#)));
        db.execute_batch("DROP TRIGGER fault;").unwrap();
        Review::json(pull());
        Review::json(pull());

        let repaired = saved();
        assert_eq!(repaired.len(), 4, "{repaired:?}");
        assert!(repaired.contains(&"unreadable".to_owned()));
        let mut provider_ids = Vec::new();
        for row in repaired.iter().filter(|row| *row != "unreadable") {
            let comment: Value = serde_json::from_str(row).unwrap();
            let id = comment["provider"]["commentId"].as_str().unwrap();
            provider_ids.push(id.to_owned());
            if id == "44" {
                assert_eq!(comment["body"], "local edit");
                assert_eq!(comment["resolved"], true);
                assert_eq!(comment["provider"]["syncState"], "dirty");
                assert_eq!(comment["provider"]["resolvedDirty"], true);
            }
        }
        provider_ids.sort();
        assert_eq!(provider_ids, ["100", "44", "99"]);

        db.execute_batch(
            "CREATE TRIGGER fault BEFORE UPDATE ON reviews
             BEGIN SELECT RAISE(ABORT, 'metadata save fault'); END;",
        )
        .unwrap();
        let failure = Review::push_json(pull());
        assert_eq!(failure["ok"], false, "{failure}");
        assert!(
            failure["errors"]
                .to_string()
                .contains("metadata save fault"),
            "{failure}"
        );
        assert_eq!(saved(), repaired);
        assert!(review.posts().is_empty());
    }
}

#[test]
fn empty_pull_reports_failed_review_target_update() {
    for target in ["main..feature", "https://github.com/owner/repo/pull/7"] {
        let review = Review::new();
        let pull = || {
            review
                .command(7, &["pull", "-t", target])
                .env("TEST_EMPTY_PULL", "yes")
                .output()
                .unwrap()
        };
        let empty = Review::json(pull());
        assert_eq!(empty["pulled"], 0, "{empty}");
        let db = Connection::open(review.db_path()).unwrap();
        db.execute_batch(
            "UPDATE reviews SET target_json = json_set(target_json, '$.prRepo', 'old-owner/repo');
             CREATE TRIGGER fault BEFORE UPDATE ON reviews
             BEGIN SELECT RAISE(ABORT, 'target save fault'); END;",
        )
        .unwrap();

        let failed = pull();
        assert!(!failed.status.success(), "{target}: {failed:?}");
        let failure = Review::push_json(failed);
        assert!(
            failure["errors"].to_string().contains("target save fault"),
            "{failure}"
        );
        assert!(failure.get("pulled").is_none(), "{failure}");
    }
}

#[test]
fn canonicalization_save_failure_stops_provider_writes() {
    let review = Review::new();
    Review::json(review.command(7, &["pull", "--pr", "7"]).output().unwrap());
    let db = Connection::open(review.db_path()).unwrap();
    db.execute(
        "UPDATE comments SET comment_json = json_set(comment_json, '$.resolved', json('true'), '$.provider.resolvedDirty', json('true')) WHERE id = 1",
        [],
    ).unwrap();
    db.execute_batch(
        "UPDATE comments SET comment_json = json_set(comment_json, '$.provider.repo', 'old-owner/repo');
         CREATE TRIGGER fault BEFORE UPDATE ON comments
         BEGIN SELECT RAISE(ABORT, 'canonicalization fault'); END;"
    ).unwrap();
    let pulled = Review::push_json(review.command(7, &["pull", "--pr", "7"]).output().unwrap());
    assert_eq!(pulled["ok"], false, "{pulled}");
    let failure = pulled["errors"].to_string();
    assert!(
        failure.contains("Save canonical review repository before pulling"),
        "{failure}"
    );
    assert!(failure.contains("canonicalization fault"), "{failure}");

    let pushed = review.push("7");
    assert_eq!(pushed["ok"], false, "{pushed}");
    let failure = pushed["errors"].to_string();
    assert!(
        failure.contains("Save canonical review repository before pushing"),
        "{failure}"
    );
    assert!(failure.contains("canonicalization fault"), "{failure}");
    assert!(!review.dir.join("thread_writes").exists());
}

#[test]
fn accepted_thread_update_reports_local_commit_failure() {
    let review = Review::new();
    Review::json(review.command(7, &["pull", "--pr", "7"]).output().unwrap());
    let db = Connection::open(review.db_path()).unwrap();
    db.execute(
        "UPDATE comments SET comment_json = json_set(comment_json, '$.resolved', json('true'), '$.provider.resolvedDirty', json('true')) WHERE id = 1",
        [],
    ).unwrap();
    db.execute_batch(
        "CREATE TABLE commit_parent (id INTEGER PRIMARY KEY);
         CREATE TABLE commit_failure (parent_id INTEGER REFERENCES commit_parent(id) DEFERRABLE INITIALLY DEFERRED);
         CREATE TRIGGER fault BEFORE UPDATE ON comments
         WHEN json_extract(NEW.comment_json, '$.provider.threadResolved') = 1
         BEGIN INSERT INTO commit_failure VALUES (1); END;"
    ).unwrap();
    let pushed = review.push("7");
    assert_eq!(pushed["ok"], false, "{pushed}");
    assert_eq!(pushed["threadsUpdated"], 1, "{pushed}");
    assert_eq!(pushed["changedComments"], serde_json::json!([]), "{pushed}");
    let failure = pushed["errors"].to_string();
    assert!(
        failure.contains("Provider accepted resolve for review thread T"),
        "{failure}"
    );
    assert!(
        failure.contains("saving the thread state failed")
            && failure.contains("commit review transaction"),
        "{failure}"
    );
    let state: bool = db.query_row(
        "SELECT json_extract(comment_json, '$.provider.threadResolved') FROM comments WHERE id = 1",
        [], |row| row.get(0)
    ).unwrap();
    assert!(!state);
    assert_eq!(
        fs::read_to_string(review.dir.join("thread_writes"))
            .unwrap()
            .lines()
            .count(),
        1
    );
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
