use crate::{
    provider_adapter, provider_pr, provider_whoami, App, ProviderPr, ReviewComment,
    ReviewProviderComment, ReviewProviderPushOps, ReviewPushChange, ReviewPushOutcome,
    ReviewRemote, ReviewSyncAction, ReviewSyncWorker, ReviewSyncWorkerResult,
};
use anyhow::{anyhow, bail, Result};
use serde_json::Value;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[derive(Debug)]
pub(crate) enum WriteFailure {
    NotAttempted(anyhow::Error),
    MayHaveSucceeded(anyhow::Error),
}

impl std::fmt::Display for WriteFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAttempted(error) | Self::MayHaveSucceeded(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for WriteFailure {}

#[derive(Clone)]
pub(crate) struct RemoteReviewContext {
    snapshot: Value,
    target: crate::remote::RemoteTarget,
    journal: Option<PublicationJournal>,
    generation: u64,
}

impl RemoteReviewContext {
    pub(crate) fn from_app(app: &App) -> Result<Self> {
        let snapshot = app
            .review_live_diff()
            .remote_snapshot
            .clone()
            .ok_or_else(|| anyhow!("Remote review snapshot is unavailable"))?;
        if snapshot["acquisition"] == "patch-v1"
            && !app
                .remote_validation
                .as_ref()
                .is_some_and(|proof| proof.matches(&snapshot))
        {
            bail!("Remote snapshot is incomplete or unvalidated. Wait for validation or refresh. Drafts were kept.");
        }
        let provider = match snapshot["provider"].as_str() {
            Some("github") => crate::ReviewProviderKind::GitHub,
            Some("gitlab") => crate::ReviewProviderKind::GitLab,
            Some("forgejo") => crate::ReviewProviderKind::Forgejo,
            _ => bail!("Remote review provider is unavailable"),
        };
        let target = crate::remote::RemoteTarget::parse_with_provider(
            snapshot["target"]
                .as_str()
                .ok_or_else(|| anyhow!("Remote review identity is unavailable"))?,
            Some(provider),
        )?;
        if !matches!(target.kind, crate::remote::RemoteTargetKind::Review(_)) {
            bail!("Provider sync requires a review URL. Commit and comparison URLs have no review identity.");
        }
        let journal = PublicationJournal::from_app(app);
        Ok(Self {
            snapshot,
            target,
            journal,
            generation: app.remote_sync_generation(),
        })
    }

    pub(crate) fn matches_app(&self, app: &App) -> bool {
        app.remote_sync_generation() == self.generation
            && app.review_live_diff().remote_snapshot.as_ref() == Some(&self.snapshot)
    }

    pub(crate) fn recover_receipts(&self, app: &mut App) -> Result<()> {
        if let Some(journal) = &self.journal {
            journal.recover_for_app(app, &self.target.canonical_url())?;
        }
        Ok(())
    }

    fn provider_pr(&self) -> Result<ProviderPr> {
        let crate::remote::RemoteTargetKind::Review(number) = self.target.kind else {
            bail!("Provider sync requires a review URL");
        };
        provider_pr(
            &ReviewRemote {
                name: self.target.host.clone(),
                provider: self.target.provider,
                host: self.target.host.clone(),
                repo: self.target.repo.clone(),
            },
            Some(&number.to_string()),
        )
    }

    fn verify_revision(&self, canceled: &AtomicBool) -> Result<()> {
        if canceled.load(Ordering::Acquire) {
            bail!("Review sync canceled; unpublished drafts were kept");
        }
        if !provider_adapter(self.target.provider)?
            .remote_snapshot_matches(&self.target, &self.snapshot)?
        {
            bail!("The provider revision changed since this diff was loaded. Refresh and review the new revision before pushing. Drafts were kept.");
        }
        if canceled.load(Ordering::Acquire) {
            bail!("Review sync canceled; unpublished drafts were kept");
        }
        Ok(())
    }

    fn verify_new_comments(&self, comments: &[ReviewComment]) -> Result<()> {
        for comment in comments {
            let content_pending = comment.can_edit
                && match comment.provider.as_ref() {
                    None => !comment.deleted && comment.in_reply_to.is_none(),
                    Some(provider) if provider.comment_id.is_empty() => !comment.deleted,
                    Some(provider) => comment.deleted || provider.sync_state == "dirty",
                };
            let resolution_pending = !comment.deleted
                && comment.provider.as_ref().is_some_and(|provider| {
                    provider.api_kind == "review"
                        && provider.thread_id.is_some()
                        && provider
                            .thread_resolved
                            .is_some_and(|remote| remote != comment.resolved)
                });
            for (pending, reviewed) in [
                (content_pending, comment.pending_snapshot.as_ref()),
                (resolution_pending, comment.resolution_snapshot.as_ref()),
            ] {
                if pending
                    && !reviewed.is_some_and(|snapshot| {
                        crate::remote::same_review_snapshot(snapshot, &self.snapshot)
                    })
                {
                    bail!("Comment {} has pending changes from a different reviewed revision or no reviewed version. Refresh, review the change and save the pending edit or toggle its resolution again before pushing. Drafts were kept.", comment.id);
                }
            }
        }
        for comment in comments
            .iter()
            .filter(|c| c.provider.is_none() && !c.deleted && c.in_reply_to.is_none())
        {
            if matches!(
                comment.anchor.kind,
                crate::app::review::ReviewTargetKind::PullRequest
            ) {
                continue;
            }
            let snapshot = comment
                .anchor
                .snapshot
                .as_ref()
                .and_then(|s| s.target.as_ref())
                .and_then(|t| t.remote_snapshot.as_ref());
            if comment.outdated
                || !snapshot.is_some_and(|snapshot| {
                    crate::remote::same_review_snapshot(snapshot, &self.snapshot)
                })
            {
                bail!("Comment {} belongs to an older or unavailable snapshot. Re-anchor it against the displayed revision before pushing. Drafts were kept.", comment.id);
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct PublicationJournal {
    review_db: std::path::PathBuf,
    review_key: String,
}

impl PublicationJournal {
    pub(crate) fn from_app(app: &App) -> Option<Self> {
        Some(Self {
            review_db: app.review_paths().db_file?,
            review_key: app.review_db_key().to_owned(),
        })
    }

    fn recover_for_app(&self, app: &mut App, destination: &str) -> Result<()> {
        for (submitted, provider) in self.receipts(destination)? {
            app.apply_review_comment_receipt(&submitted, provider);
        }
        Ok(())
    }

    fn saved_comment(&self, local_key: &str) -> Result<Option<ReviewComment>> {
        let conn = rusqlite::Connection::open_with_flags(
            &self.review_db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        Ok(saved_draft(&conn, local_key, &self.review_key)?)
    }

    fn pending_state_matches(&self, draft: &ReviewComment) -> Result<bool> {
        Ok(self.saved_comment(&draft.local_key)?.is_some_and(|saved| {
            saved.body == draft.body
                && saved.deleted == draft.deleted
                && saved.resolved == draft.resolved
                && saved.pending_snapshot == draft.pending_snapshot
                && saved.resolution_snapshot == draft.resolution_snapshot
        }))
    }

    fn lock(&self, destination: &str, import: bool) -> Result<std::fs::File> {
        let path = self.review_db.with_file_name(format!(
            "provider-sync-{}.lock",
            crate::review_hash(destination)
        ));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let result = if import {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match result {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                bail!("A push or pull is still running for this review. Try again after it completes.")
            }
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn path(&self) -> std::path::PathBuf {
        self.review_db.with_file_name("provider-sync.db")
    }

    fn receipts(&self, destination: &str) -> Result<Vec<(ReviewComment, ReviewProviderComment)>> {
        let path = self.path();
        if !path.try_exists()? {
            return Ok(Vec::new());
        }
        let conn = Self::open(path)?;
        let mut stmt = conn.prepare(
            "SELECT operation_key, submitted, receipt FROM mutations WHERE receipt IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut receipts = Vec::new();
        for row in rows {
            let (key, submitted, receipt) = row?;
            let key: Value = serde_json::from_str(&key)?;
            if key[0].as_str() != Some(destination) {
                continue;
            }
            let submitted = serde_json::from_str(&submitted)?;
            let mut provider = serde_json::from_str(&receipt)?;
            complete_reply_metadata(&submitted, &mut provider);
            receipts.push((submitted, provider));
        }
        Ok(receipts)
    }

    fn open(path: std::path::PathBuf) -> Result<rusqlite::Connection> {
        let conn = rusqlite::Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS mutations (operation_key TEXT PRIMARY KEY, submitted TEXT NOT NULL, receipt TEXT);",
        )?;
        Ok(conn)
    }
}

pub(crate) fn prepare_provider_import(
    app: &mut App,
    pr: &ProviderPr,
) -> Result<Option<std::fs::File>> {
    let Some(journal) = PublicationJournal::from_app(app) else {
        return Ok(None);
    };
    let destination = if app.is_remote_session() {
        RemoteReviewContext::from_app(app)?.target.canonical_url()
    } else {
        traditional_destination(pr)
    };
    // A provider can expose the new comment before its POST returns a receipt.
    // Keep publication out of the replay and import window for this destination.
    let guard = journal.lock(&destination, true)?;
    let receipts = journal.receipts(&destination)?;
    app.load_missing_receipt_drafts(&journal.review_db, &receipts)?;
    for (submitted, provider) in receipts {
        app.apply_review_comment_receipt(&submitted, provider);
    }
    Ok(Some(guard))
}

pub(crate) fn complete_reply_metadata(
    submitted: &ReviewComment,
    provider: &mut ReviewProviderComment,
) {
    if let Some(parent) = submitted
        .provider
        .as_ref()
        .filter(|link| link.comment_id.is_empty() && link.in_reply_to_id.is_some())
    {
        provider.in_reply_to_id.clone_from(&parent.in_reply_to_id);
        provider.thread_id.clone_from(&parent.thread_id);
        provider.thread_resolved = parent.thread_resolved;
        provider.resolved_dirty = parent.resolved_dirty;
    }
}

fn traditional_destination(pr: &ProviderPr) -> String {
    crate::remote::RemoteTarget {
        provider: pr.provider,
        host: pr.host.to_ascii_lowercase(),
        repo: pr.repo.clone(),
        kind: crate::remote::RemoteTargetKind::Review(pr.number),
    }
    .canonical_url()
}

pub(crate) fn push_traditional(
    mut comments: Vec<ReviewComment>,
    pr: &ProviderPr,
    user: &crate::ProviderUser,
    journal: Option<&PublicationJournal>,
) -> Result<ReviewPushOutcome> {
    let mut inner = provider_adapter(pr.provider)?.push_ops(pr, user);
    let Some(journal) = journal else {
        return crate::push_review_comments_to_provider_with_ops(comments, pr, inner.as_mut());
    };
    let destination = traditional_destination(pr);
    let mut recovered = Vec::new();
    let mut stale = std::collections::BTreeSet::new();
    let mut replayed = std::collections::BTreeMap::new();
    for (submitted, provider) in journal.receipts(&destination)? {
        let Some(current) = comments
            .iter_mut()
            .find(|c| c.local_key == submitted.local_key)
        else {
            continue;
        };
        let mut merged = current.clone();
        if !crate::app::review::merge_review_comment_receipt(
            &mut merged,
            &submitted,
            provider.clone(),
        ) {
            continue;
        }
        let pending_thread = provider.thread_id.as_ref().filter(|_| {
            !current.deleted
                && provider.api_kind == "review"
                && provider
                    .thread_resolved
                    .is_some_and(|resolved| resolved != current.resolved)
        });
        if current.deleted || current.body != submitted.body || pending_thread.is_some() {
            if !journal.pending_state_matches(current)? {
                stale.insert(current.id);
                continue;
            }
            replayed.insert(
                current.local_key.clone(),
                ReplayedDraft {
                    comment: current.clone(),
                    pending_thread: pending_thread.cloned(),
                },
            );
        }
        *current = merged;
        recovered.push(ReviewPushChange {
            id: current.id,
            submitted,
            provider,
        });
    }
    comments.retain(|comment| !stale.contains(&comment.id));
    let mut ops = JournaledPushOps {
        inner,
        journal: Some(journal),
        destination,
        reviewed: None,
        selected: None,
        replayed,
    };
    let mut outcome = crate::push_review_comments_to_provider_with_ops(comments, pr, &mut ops)?;
    recovered.append(&mut outcome.changes);
    outcome.changes = recovered;
    outcome.skipped += stale.len();
    outcome.warnings.extend(stale.into_iter().map(|id| {
        format!("Comment {id} changed during this push. Reload the review and push again to recover it.")
    }));
    Ok(outcome)
}

/// Skips rows that this version cannot decode: they must not block other comments.
pub(crate) fn saved_draft(
    review_db: &rusqlite::Connection,
    local_key: &str,
    review_key: &str,
) -> rusqlite::Result<Option<ReviewComment>> {
    let drafts = review_db
        .prepare(
            "SELECT comment_json FROM comments WHERE CASE WHEN json_valid(comment_json)
             THEN json_extract(comment_json, '$.localKey') END = ?1
             ORDER BY review_key = ?2 DESC, updated_at DESC",
        )?
        .query_map([local_key, review_key], |row| {
            Ok(crate::app::review::decode_stored_comment(row.get_ref(0)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(drafts.into_iter().flatten().next())
}

struct ReplayedDraft {
    comment: ReviewComment,
    pending_thread: Option<String>,
}

struct JournaledPushOps<'a> {
    inner: Box<dyn ReviewProviderPushOps + 'a>,
    journal: Option<&'a PublicationJournal>,
    destination: String,
    reviewed: Option<(&'a RemoteReviewContext, &'a AtomicBool)>,
    selected: Option<ReviewComment>,
    replayed: std::collections::BTreeMap<String, ReplayedDraft>,
}

impl JournaledPushOps<'_> {
    fn verify_revision(&self) -> Result<()> {
        if let Some((context, canceled)) = self.reviewed {
            context.verify_revision(canceled)?;
        }
        Ok(())
    }

    fn verify_replayed_draft(&self, draft: &ReplayedDraft) -> Result<()> {
        let journal = self
            .journal
            .ok_or_else(|| anyhow!("Publishing requires persistent review storage"))?;
        if !journal.pending_state_matches(&draft.comment)? {
            bail!("Comment {} changed during this push. Reload the review and push again to recover it.", draft.comment.id);
        }
        Ok(())
    }

    fn verify_selected_replay(&self) -> Result<()> {
        if let Some(draft) = self
            .selected
            .as_ref()
            .and_then(|comment| self.replayed.get(&comment.local_key))
        {
            self.verify_replayed_draft(draft)?;
        }
        Ok(())
    }

    fn mutate(
        &mut self,
        operation: &str,
        execute: impl FnOnce(&mut dyn ReviewProviderPushOps) -> Result<ReviewProviderComment>,
    ) -> Result<ReviewProviderComment> {
        self.verify_revision()?;
        let comment = self
            .selected
            .as_ref()
            .ok_or_else(|| anyhow!("Missing pending operation"))?;
        let journal = self
            .journal
            .ok_or_else(|| anyhow!("Publishing requires persistent review storage"))?;
        let conn = PublicationJournal::open(journal.path())?;
        let key = serde_json::to_string(&(&self.destination, &comment.local_key, operation))?;
        use rusqlite::OptionalExtension;
        let receipt: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT submitted, receipt FROM mutations WHERE operation_key = ?1",
                [&key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((submitted, receipt)) = receipt {
            return match receipt {
                Some(receipt) => {
                    let submitted: ReviewComment = serde_json::from_str(&submitted)?;
                    if submitted.body != comment.body {
                        bail!("The published draft for comment {} changed during this push. Reload the review and push again to recover it.", comment.id);
                    }
                    Ok(serde_json::from_str(&receipt)?)
                },
                None => Err(anyhow!("Comment {} has an uncertain publication outcome. Pull and inspect the provider before retrying; automatic reposting is blocked to prevent duplicates.", comment.id)),
            };
        }
        let saved = journal.saved_comment(&comment.local_key)?
            .ok_or_else(|| anyhow!("Draft identity was not saved. Check review storage and save the draft before pushing."))?;
        if saved.deleted
            || saved.body != comment.body
            || saved.pending_snapshot != comment.pending_snapshot
        {
            bail!("The saved draft changed during publication. Check the draft and push again.");
        }
        let _publication_guard = journal.lock(&self.destination, false)?;
        let claimed = conn.execute(
            "INSERT INTO mutations (operation_key, submitted, receipt) VALUES (?1, ?2, NULL)
             ON CONFLICT(operation_key) DO NOTHING",
            rusqlite::params![&key, serde_json::to_string(comment)?],
        )?;
        if claimed == 0 {
            bail!("Another push claimed comment {}. Check the provider or push again to recover a completed publication.", comment.id);
        }
        match execute(self.inner.as_mut()) {
            Ok(mut provider) => {
                complete_reply_metadata(comment, &mut provider);
                conn.execute(
                    "UPDATE mutations SET receipt = ?2 WHERE operation_key = ?1",
                    rusqlite::params![key, serde_json::to_string(&provider)?],
                )?;
                Ok(provider)
            }
            Err(error) => {
                let retry_safe = match error.downcast_ref::<WriteFailure>() {
                    Some(WriteFailure::NotAttempted(_)) => true,
                    Some(WriteFailure::MayHaveSucceeded(_)) => false,
                    None => confirmed_rejection(&error),
                };
                if retry_safe {
                    conn.execute("DELETE FROM mutations WHERE operation_key = ?1", [&key])?;
                }
                Err(error)
            }
        }
    }
}

fn confirmed_rejection(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    let Some(diagnostic) = message.strip_prefix("Remote request failed: ") else {
        return false;
    };
    [400, 401, 403, 404, 409, 422, 429].iter().any(|status| {
        diagnostic == format!("HTTP {status}")
            || diagnostic.ends_with(&format!("(HTTP {status})"))
            || diagnostic == format!("curl: (22) The requested URL returned error: {status}")
    })
}

impl ReviewProviderPushOps for JournaledPushOps<'_> {
    fn select_comment(&mut self, comment: &ReviewComment) {
        self.selected = Some(comment.clone());
    }
    fn provider_label(&self) -> &'static str {
        self.inner.provider_label()
    }
    fn create_root(&mut self, comment: &ReviewComment) -> Result<ReviewProviderComment> {
        self.mutate("create", |inner| inner.create_root(comment))
    }
    fn create_reply(
        &mut self,
        provider: &ReviewProviderComment,
        body: &str,
    ) -> Result<ReviewProviderComment> {
        self.mutate("reply", |inner| inner.create_reply(provider, body))
    }
    fn update(
        &mut self,
        provider: &ReviewProviderComment,
        body: &str,
    ) -> Result<ReviewProviderComment> {
        self.verify_revision()?;
        self.verify_selected_replay()?;
        self.inner.update(provider, body)
    }
    fn delete(&mut self, provider: &ReviewProviderComment) -> Result<()> {
        self.verify_revision()?;
        self.verify_selected_replay()?;
        self.inner.delete(provider)
    }
    fn set_thread_resolved(&mut self, thread_id: &str, resolved: bool) -> Result<()> {
        self.verify_revision()?;
        for draft in self
            .replayed
            .values()
            .filter(|draft| draft.pending_thread.as_deref() == Some(thread_id))
        {
            self.verify_replayed_draft(draft)?;
        }
        self.inner.set_thread_resolved(thread_id, resolved)
    }
}

pub(crate) fn spawn(
    action: ReviewSyncAction,
    context: RemoteReviewContext,
    comments: Vec<ReviewComment>,
) -> ReviewSyncWorker {
    let (tx, rx) = std::sync::mpsc::channel();
    let canceled = Arc::new(AtomicBool::new(false));
    let worker = ReviewSyncWorker {
        rx,
        remote_context: Some(context.clone()),
        canceled: canceled.clone(),
    };
    std::thread::spawn(move || {
        let result = (|| {
            let pr = context.provider_pr()?;
            let user = provider_whoami(&pr)?;
            if canceled.load(Ordering::Acquire) {
                bail!("Review sync canceled");
            }
            if action == ReviewSyncAction::Push {
                if context.snapshot["afterRevision"].as_str() != Some(pr.head_commit.as_str()) {
                    bail!("The provider head changed. Refresh and review the new revision before pushing. Drafts were kept.");
                }
                let base_matches = match pr.provider {
                    crate::ReviewProviderKind::GitLab => {
                        context.snapshot["beforeRevision"].as_str() == Some(pr.base_commit.as_str())
                            && context.snapshot["reviewVersion"]["start_sha"].as_str()
                                == pr.start_commit.as_deref()
                    }
                    _ => {
                        context.snapshot["reviewVersion"]["baseTip"].as_str()
                            == Some(pr.base_commit.as_str())
                    }
                };
                if !base_matches {
                    bail!("The provider base changed. Refresh and review the new revision before pushing. Drafts were kept.");
                }
                context.verify_revision(&canceled)?;
                context.verify_new_comments(&comments)?;
                let mut ops = JournaledPushOps {
                    inner: provider_adapter(pr.provider)?.push_ops(&pr, &user),
                    journal: context.journal.as_ref(),
                    destination: context.target.canonical_url(),
                    reviewed: Some((&context, &canceled)),
                    selected: None,
                    replayed: Default::default(),
                };
                let outcome =
                    crate::push_review_comments_to_provider_with_ops(comments, &pr, &mut ops)?;
                drop(ops);
                Ok(ReviewSyncWorkerResult::Push {
                    action,
                    pr: Box::new(pr),
                    user,
                    outcome,
                })
            } else {
                let data = crate::fetch_provider_comments_for_pull(pr, user)?;
                Ok(ReviewSyncWorkerResult::Pull {
                    action,
                    data: Box::new(data),
                })
            }
        })();
        let _ = tx.send(result);
    });
    worker
}

pub(crate) fn run_cli(
    action: ReviewSyncAction,
    url: &str,
    json: bool,
    config: &crate::config::Config,
    args: &crate::Args,
) -> Result<()> {
    let mut app = crate::review_app_for_target(config, args, Some(url), true)?;
    crate::print_review_notices(&mut app);
    let context = RemoteReviewContext::from_app(&app)?;
    context.recover_receipts(&mut app)?;
    let worker = spawn(action, context, app.review_comments_for_sync());
    let result = worker
        .rx
        .recv()
        .map_err(|_| anyhow!("Review sync worker stopped"))??;
    let output = match result {
        ReviewSyncWorkerResult::Pull { data, .. } => {
            let pr = data.pr().clone();
            app.set_review_pull_request_target(Some(crate::review_pull_request_target(&pr)));
            crate::set_review_pr_target_metadata(&mut app, &pr);
            let stats = crate::apply_provider_comments_to_app(&mut app, *data)?;
            serde_json::json!({"ok": true, "pulled": stats.pulled, "skipped": stats.skipped})
        }
        ReviewSyncWorkerResult::Push { outcome, .. } => {
            let stats = crate::apply_push_outcome_to_app(&mut app, outcome);
            serde_json::json!({"ok": stats.warnings.is_empty(), "created": stats.created, "updated": stats.updated, "deleted": stats.deleted, "threadsUpdated": stats.threads_updated, "warnings": stats.warnings})
        }
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&crate::review_json_with_target(&app, output.clone()))?
        );
    } else if action == ReviewSyncAction::Pull {
        println!("Pulled {} comments.", output["pulled"]);
    } else {
        println!(
            "Pushed {} created, {} updated and {} deleted comments; {} thread updates.",
            output["created"], output["updated"], output["deleted"], output["threadsUpdated"]
        );
    }
    if output["ok"] == false {
        bail!(
            "Some changes could not be published. Drafts were kept: {}",
            output["warnings"]
        );
    }
    Ok(())
}
