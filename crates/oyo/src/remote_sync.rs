use crate::{
    provider_adapter, provider_pr, provider_whoami, App, ProviderPr, ReviewComment,
    ReviewProviderComment, ReviewProviderPushOps, ReviewPushOutcome, ReviewRemote,
    ReviewSyncAction, ReviewSyncWorker, ReviewSyncWorkerResult,
};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[derive(Debug)]
pub(crate) enum WriteFailure {
    NotAttempted(anyhow::Error),
    Rejected(anyhow::Error),
    Unsupported(anyhow::Error),
    MayHaveSucceeded(anyhow::Error),
}

impl std::fmt::Display for WriteFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAttempted(error)
            | Self::Rejected(error)
            | Self::Unsupported(error)
            | Self::MayHaveSucceeded(error) => write!(formatter, "{error:#}"),
        }
    }
}

impl std::error::Error for WriteFailure {}

impl WriteFailure {
    fn provider(error: anyhow::Error) -> Self {
        match error.downcast::<Self>() {
            Ok(failure) => failure,
            Err(error) if confirmed_rejection(&error) => Self::Rejected(error),
            Err(error) => Self::MayHaveSucceeded(error),
        }
    }

    fn preparation(error: anyhow::Error) -> anyhow::Error {
        match error.downcast::<Self>() {
            Ok(failure) => failure.into(),
            Err(error) => Self::NotAttempted(error).into(),
        }
    }
}

#[derive(Default)]
pub(crate) struct PublicationStatus {
    pub(crate) replayed: bool,
    pub(crate) journal_error: Option<anyhow::Error>,
}

pub(crate) fn report_write_failure(
    action: &str,
    error: anyhow::Error,
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    match WriteFailure::provider(error) {
        failure @ WriteFailure::NotAttempted(_) => {
            errors.push(format!("{action} did not reach the provider: {failure}"));
        }
        failure @ WriteFailure::Rejected(_) => {
            errors.push(format!("Provider rejected {action}: {failure}"));
        }
        failure @ WriteFailure::MayHaveSucceeded(_) => errors.push(format!(
            "Uncertain publication outcome for {action}: {failure}. Pull and inspect the provider before retrying."
        )),
        failure @ WriteFailure::Unsupported(_) => warnings.push(format!("{action}: {failure}")),
    }
}

pub(crate) fn receipt_operation(submitted: &ReviewComment) -> &'static str {
    match submitted.provider.as_ref() {
        _ if submitted.deleted => "delete",
        None => "create",
        Some(link) if link.comment_id.is_empty() => "reply",
        Some(_) => "update",
    }
}

pub(crate) fn receipt_save_error(
    submitted: &ReviewComment,
    provider: &ReviewProviderComment,
    step: &str,
    error: anyhow::Error,
) -> anyhow::Error {
    anyhow!(
        "Provider accepted {} for comment {} (provider ID {}), but {step} failed: {error:#}. Pull and inspect the provider before retrying.",
        receipt_operation(submitted), submitted.id, provider.comment_id
    )
}

fn apply_recovered_receipt(
    app: &mut App,
    submitted: &ReviewComment,
    provider: ReviewProviderComment,
) -> Result<()> {
    app.apply_review_comment_receipt(submitted, provider.clone())
        .map_err(|error| {
            receipt_save_error(submitted, &provider, "saving the recovered receipt", error)
        })?;
    Ok(())
}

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
                    Some(provider) if comment.deleted => provider.sync_state == "deleted",
                    Some(provider) => provider.sync_state == "dirty",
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
        for (submitted, provider) in self
            .receipts(destination)
            .context("Read publication receipts")?
        {
            apply_recovered_receipt(app, &submitted, provider)?;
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
        apply_recovered_receipt(app, &submitted, provider)?;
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

pub(crate) struct TraditionalPush {
    comments: Vec<ReviewComment>,
    journal: Option<PublicationJournal>,
    destination: String,
    replayed: std::collections::BTreeMap<String, ReplayedDraft>,
    warnings: Vec<String>,
}

pub(crate) fn prepare_traditional_push(app: &mut App, pr: &ProviderPr) -> Result<TraditionalPush> {
    app.canonicalize_review_provider_repo(pr.provider.id(), pr.number, &pr.repo)
        .context("Save canonical review repository before pushing")?;
    let mut push = TraditionalPush {
        comments: app
            .review_comments_for_sync()
            .context("Save review draft identities before pushing")?,
        journal: PublicationJournal::from_app(app),
        destination: traditional_destination(pr),
        replayed: Default::default(),
        warnings: Vec::new(),
    };
    let Some(journal) = &push.journal else {
        return Ok(push);
    };
    let mut stale = std::collections::BTreeSet::new();
    let mut recovered = std::collections::BTreeSet::new();
    for (submitted, provider) in journal
        .receipts(&push.destination)
        .context("Read publication receipts")?
    {
        let Some(current) = push
            .comments
            .iter()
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
        let has_pending_change = current.deleted
            || current.body != submitted.body
            || pending_replayed_thread(current, &provider).is_some();
        if has_pending_change && !journal.pending_state_matches(current)? {
            stale.insert(current.local_key.clone());
            push.warnings.push(format!(
                "Comment {} changed during this push. Reload the review and push again to recover it.",
                current.id
            ));
            continue;
        }
        apply_recovered_receipt(app, &submitted, provider)?;
        recovered.insert(current.local_key.clone());
    }
    push.comments = app
        .review_comments_for_sync()
        .context("Save review draft identities before pushing")?;
    push.comments
        .retain(|comment| !stale.contains(&comment.local_key));
    // Saving a receipt can reconcile an edit made after we loaded the review.
    // Check the resulting draft again at dispatch before publishing that edit.
    for comment in push
        .comments
        .iter()
        .filter(|comment| recovered.contains(&comment.local_key))
    {
        push.replayed.insert(
            comment.local_key.clone(),
            ReplayedDraft {
                comment: comment.clone(),
                pending_thread: comment
                    .provider
                    .as_ref()
                    .and_then(|provider| pending_replayed_thread(comment, provider))
                    .cloned(),
            },
        );
    }
    Ok(push)
}

fn pending_replayed_thread<'a>(
    comment: &ReviewComment,
    provider: &'a ReviewProviderComment,
) -> Option<&'a String> {
    provider.thread_id.as_ref().filter(|_| {
        !comment.deleted
            && provider.api_kind == "review"
            && provider
                .thread_resolved
                .is_some_and(|resolved| resolved != comment.resolved)
    })
}

pub(crate) fn push_traditional(
    push: TraditionalPush,
    pr: &ProviderPr,
    user: &crate::ProviderUser,
) -> Result<ReviewPushOutcome> {
    let mut inner = provider_adapter(pr.provider)?.push_ops(pr, user);
    let Some(journal) = &push.journal else {
        return crate::push_review_comments_to_provider_with_ops(push.comments, pr, inner.as_mut());
    };
    let mut ops = JournaledPushOps {
        inner,
        journal: Some(journal),
        destination: push.destination,
        reviewed: None,
        selected: None,
        replayed: push.replayed,
        publication: PublicationStatus::default(),
    };
    let mut outcome =
        crate::push_review_comments_to_provider_with_ops(push.comments, pr, &mut ops)?;
    outcome.skipped += push.warnings.len();
    outcome.warnings.extend(push.warnings);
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
    publication: PublicationStatus,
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
                    self.publication.replayed = true;
                    Ok(serde_json::from_str(&receipt)?)
                }
                None => Err(WriteFailure::MayHaveSucceeded(anyhow!(
                    "a previous publication claim has no receipt; automatic reposting is blocked"
                ))
                .into()),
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
            return Err(WriteFailure::MayHaveSucceeded(anyhow!(
                "another push claimed this comment"
            ))
            .into());
        }
        match execute(self.inner.as_mut()) {
            Ok(mut provider) => {
                complete_reply_metadata(comment, &mut provider);
                let save = (|| -> Result<()> {
                    let written = conn.execute(
                        "UPDATE mutations SET receipt = ?2 WHERE operation_key = ?1",
                        rusqlite::params![key, serde_json::to_string(&provider)?],
                    )?;
                    anyhow::ensure!(written == 1, "Publication claim is missing");
                    Ok(())
                })();
                self.publication.journal_error = save.err();
                Ok(provider)
            }
            Err(error) => {
                let failure = WriteFailure::provider(error);
                if matches!(
                    failure,
                    WriteFailure::NotAttempted(_) | WriteFailure::Rejected(_)
                ) {
                    if let Err(cleanup) =
                        conn.execute("DELETE FROM mutations WHERE operation_key = ?1", [&key])
                    {
                        return Err(match failure {
                            WriteFailure::Rejected(error) => WriteFailure::Rejected(error.context(
                                format!("Could not clear the publication claim: {cleanup}"),
                            )),
                            WriteFailure::NotAttempted(error) => {
                                WriteFailure::NotAttempted(error.context(format!(
                                    "Could not clear the publication claim: {cleanup}"
                                )))
                            }
                            _ => unreachable!(),
                        }
                        .into());
                    }
                }
                Err(failure.into())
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
    fn take_publication_status(&mut self) -> PublicationStatus {
        std::mem::take(&mut self.publication)
    }
    fn provider_label(&self) -> &'static str {
        self.inner.provider_label()
    }
    fn create_root(&mut self, comment: &ReviewComment) -> Result<ReviewProviderComment> {
        self.mutate("create", |inner| inner.create_root(comment))
            .map_err(WriteFailure::preparation)
    }
    fn create_reply(
        &mut self,
        provider: &ReviewProviderComment,
        body: &str,
    ) -> Result<ReviewProviderComment> {
        self.mutate("reply", |inner| inner.create_reply(provider, body))
            .map_err(WriteFailure::preparation)
    }
    fn update(
        &mut self,
        provider: &ReviewProviderComment,
        body: &str,
    ) -> Result<ReviewProviderComment> {
        self.verify_revision().map_err(WriteFailure::preparation)?;
        self.verify_selected_replay()
            .map_err(WriteFailure::preparation)?;
        self.inner.update(provider, body)
    }
    fn delete(&mut self, provider: &ReviewProviderComment) -> Result<()> {
        self.verify_revision().map_err(WriteFailure::preparation)?;
        self.verify_selected_replay()
            .map_err(WriteFailure::preparation)?;
        self.inner.delete(provider)
    }
    fn set_thread_resolved(&mut self, thread_id: &str, resolved: bool) -> Result<()> {
        self.verify_revision().map_err(WriteFailure::preparation)?;
        for draft in self
            .replayed
            .values()
            .filter(|draft| draft.pending_thread.as_deref() == Some(thread_id))
        {
            self.verify_replayed_draft(draft)
                .map_err(WriteFailure::preparation)?;
        }
        self.inner.set_thread_resolved(thread_id, resolved)
    }
}

pub(crate) fn spawn(
    action: ReviewSyncAction,
    context: RemoteReviewContext,
    push: Option<(ProviderPr, crate::ProviderUser, Vec<ReviewComment>)>,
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
            if let Some((pr, user, comments)) = push {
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
                    publication: PublicationStatus::default(),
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
                let pr = context.provider_pr()?;
                let user = provider_whoami(&pr)?;
                if canceled.load(Ordering::Acquire) {
                    bail!("Review sync canceled");
                }
                if action == ReviewSyncAction::Push {
                    return Ok(ReviewSyncWorkerResult::PushReady {
                        action,
                        pr: Box::new(pr),
                        user,
                    });
                }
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
    if action != ReviewSyncAction::Push {
        context.recover_receipts(&mut app)?;
    }
    let worker = spawn(action, context.clone(), None);
    let first = receive(&worker)?;
    let result = match first {
        ReviewSyncWorkerResult::PushReady { action, pr, user } => receive(
            &crate::start_prepared_review_push(&mut app, action, *pr, user, Some(context))?,
        )?,
        result => result,
    };
    match result {
        ReviewSyncWorkerResult::Pull { data, .. } => {
            let pr = data.pr().clone();
            app.set_review_pull_request_target(Some(crate::review_pull_request_target(&pr)));
            crate::set_review_pr_target_metadata(&mut app, &pr);
            let stats = crate::apply_provider_comments_to_app(&mut app, *data)?;
            if json {
                print_json(
                    &app,
                    serde_json::json!({"ok": true, "pulled": stats.pulled, "skipped": stats.skipped}),
                )?;
            } else {
                println!("Pulled {} comments.", stats.pulled);
            }
            Ok(())
        }
        ReviewSyncWorkerResult::Push { outcome, .. } => {
            let stats = crate::apply_push_outcome_to_app(&mut app, outcome);
            if json {
                print_json(&app, stats.json())?;
            } else {
                println!(
                    "Pushed {} created, {} updated and {} deleted comments; {} thread updates.",
                    stats.created, stats.updated, stats.deleted, stats.threads_updated
                );
                for warning in &stats.warnings {
                    eprintln!("Warning: {warning}");
                }
            }
            stats.finish()
        }
        ReviewSyncWorkerResult::PushReady { .. } => {
            unreachable!("push preparation starts a mutation worker")
        }
    }
}

fn receive(worker: &ReviewSyncWorker) -> Result<ReviewSyncWorkerResult> {
    worker
        .rx
        .recv()
        .map_err(|_| anyhow!("Review sync worker stopped"))?
}

fn print_json(app: &App, output: Value) -> Result<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(&crate::review_json_with_target(app, output))?
    );
    Ok(())
}
