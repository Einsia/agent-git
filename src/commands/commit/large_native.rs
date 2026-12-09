use super::super::plumbing::{BlobWriter, Content};
use super::*;
use crate::adapter::{Event, claude_code, codex, native_snapshot};
use crate::domain::privacy::{projector::Mode, service};
use anyhow::ensure;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Seek as _, Write as _};

#[derive(Debug, thiserror::Error)]
#[error(
    "{0}. Earlier executions are saved locally through byte {1}. Repeat import on the same branch to continue"
)]
pub(crate) struct CheckpointedImport(String, u64);

pub(super) fn import(
    store: &Store,
    repo: &Repo,
    branch: &str,
    link: Link,
    owner: &str,
    opts: &SettleOpts,
) -> CmdResult {
    match import_once(store, repo, branch, link.clone(), owner, opts, None) {
        Err(error)
            if matches!(
                error.downcast_ref(),
                Some(
                    native_snapshot::Unavailable::Changed
                        | native_snapshot::Unavailable::Incomplete
                )
            ) =>
        {
            import_once(store, repo, branch, link, owner, opts, None).context(
                "native save retried after the rollout changed; retry once the writer is idle",
            )
        }
        result => result,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn save_stop(
    store: &Store,
    repo: &Repo,
    branch: &str,
    link: Link,
    owner: &str,
    opts: &SettleOpts,
    boundary: &StopReceipt,
    request: &mut dyn QueuedStop,
) -> CmdResult {
    import_once(
        store,
        repo,
        branch,
        link,
        owner,
        opts,
        Some((boundary, request)),
    )
}

#[allow(clippy::too_many_arguments)]
fn import_once(
    store: &Store,
    repo: &Repo,
    branch: &str,
    mut link: Link,
    owner: &str,
    opts: &SettleOpts,
    mut queued: Option<(&StopReceipt, &mut dyn QueuedStop)>,
) -> CmdResult {
    let runtime = link.source.clone();
    let codex = runtime == "codex";
    let mut claude = (!codex)
        .then(|| {
            ClaudeRollout::open(
                &link,
                opts.completed_only,
                queued.as_ref().map(|(input, _)| input.bytes),
            )
        })
        .transpose()?;
    let tip = optional_branch_commit(repo, &format!("refs/heads/{branch}"))?
        .context("streamed save needs a declared session branch")?;
    let mut snapshot = meta::read_at_ref_result(repo, &tip)?.context("missing branch metadata")?;
    let source_link = link.clone();
    let explicit_name = opts.milestone.is_some() || opts.tag.is_some();
    let name_latest = explicit_name && opts.milestone_turn.is_none();
    let pending_name = (!explicit_name)
        .then_some(link.pending_milestone.as_ref())
        .flatten();
    let requested_tag = opts.tag.clone().or_else(|| pending_name?.tag.clone());
    if let Some(tag) = requested_tag.as_deref()
        && let Some(code) = super::super::tag::refuse_session_tag(repo, tag)?
    {
        return Ok(code);
    }
    ensure!(
        snapshot.is_session_line()
            && snapshot.runtime == runtime
            && meta::is_bare_id(&snapshot.session),
        "expected a {runtime} session line"
    );
    let (log, view) =
        storage::local_v1_sequences(repo.root(), &tip)?.context("expected a v1 session line")?;
    let saved = link.native_checkpoint.as_ref();
    if let Some(checkpoint) = saved {
        ensure!(
            snapshot.turn.is_some_and(|turn| turn > 0)
                && snapshot.runtime_instances.contains(&link.session_id)
                && snapshot.baseline_bytes == Some(checkpoint.bytes)
                && checkpoint.bytes > 0
                && !log.is_empty()
                && log.ends_with(&view),
            "native checkpoint does not match the saved turn"
        );
        if checkpoint.tip != tip {
            crate::domain::archive_history::verify_checkpoint_file_chain(
                repo,
                &checkpoint.tip,
                &tip,
            )
            .context("native checkpoint does not match the saved turn")?;
        }
    } else if log.is_empty() {
        ensure!(
            snapshot.turn.is_none()
                && log.is_empty()
                && view.is_empty()
                && repo
                    .git(&["ls-tree", &tip, "--", meta::EVENTS_DIR])?
                    .is_empty(),
            "streamed save cannot replace existing session evidence"
        );
    } else {
        ensure!(
            snapshot.turn.is_some_and(|turn| turn > 0) && log.ends_with(&view),
            "invalid published session history"
        );
    }
    ensure!(
        repo.git(&["ls-tree", &tip, "--", "privacy/envelope.json"])?
            .is_empty(),
        "streamed save cannot replace encrypted evidence"
    );
    super::super::plumbing::ensure_v1_upgrade_preflight(repo, &tip)?;
    let (author, email) = commit_author(repo, owner)?;
    snapshot.committer_account = credentials::current_account()?;
    snapshot.kind = Kind::Turn;
    snapshot.milestone = None;
    let archived_instances = snapshot.runtime_instances.clone();
    if log.is_empty() {
        snapshot.runtime_instances = vec![link.session_id.clone()];
        snapshot.capture = opts.capture.then(|| meta::CaptureOrigin {
            runtime: runtime.clone(),
            session: link.session_id.clone(),
        });
        snapshot.title =
            crate::adapter::native_title::native_title(&runtime, &link.session_id, "", None);
    } else if !snapshot.runtime_instances.contains(&link.session_id) {
        snapshot.runtime_instances.push(link.session_id.clone());
    }
    let mut projected_prefix = false;
    let mut parent = tip.clone();
    let mut turn_parent = tip.clone();
    let mut message = String::new();
    let mut header = None;
    let mut execution = tempfile::tempfile()?;
    let mut record_count = 0;
    let mut execution_bytes = 0usize;
    let writer = BlobWriter::open(repo)?;
    let mut sequence = String::new();
    for id in &log {
        sequence.push_str(id);
        sequence.push('\n');
    }
    let mut view_start = sequence.len() - view.iter().map(|id| id.len() + 1).sum::<usize>();
    let mut source_hash = Sha256::new();
    let mut end = 0u64;
    let mut checkpoint = None;
    let mut turns = snapshot.turn.unwrap_or(0);
    let mut count = log.len();
    let mut named = None;
    let mut observed_bytes = 0usize;
    let previous_ids: std::collections::HashSet<_> = log.iter().collect();
    let mut prefix = if saved.is_none() { log.as_slice() } else { &[] };
    let mut candidates = std::collections::HashMap::new();
    let mut executions = 0;
    let mut deferred = false;
    let mut stopped = None;
    let boundary = queued.as_ref().map(|(boundary, _)| *boundary);
    let input_limit = boundary.map_or(u64::MAX, |boundary| boundary.bytes as u64);
    let mut queued_prefix = Sha256::new();
    let saved_after_input = saved.is_some_and(|checkpoint| checkpoint.bytes > input_limit);
    let known_input = saved
        .into_iter()
        .chain(link.settled_prefixes.iter())
        .find(|checkpoint| {
            boundary.is_some_and(|boundary| {
                checkpoint.bytes == input_limit && checkpoint.sha256 == boundary.sha256
            })
        })
        .map(|checkpoint| checkpoint.tip.as_str());
    verify_queued_coverage(repo, known_input, Some(&tip))?;
    let mut stop_evidence = CodexStopEvidence::default();
    let boundaries = claude
        .as_mut()
        .map(|source| std::mem::take(&mut source.boundaries));
    let save_record = |line: &[u8]| {
        observed_bytes = observed_bytes
            .checked_add(line.len())
            .context("native source position overflow")?;
        if let Some(boundary) = boundary {
            let observed = end.min(input_limit);
            if observed == input_limit {
                return Ok(());
            }
            ensure!(
                line.len() as u64 <= input_limit - observed,
                QueuedInputUnavailable
            );
            queued_prefix.update(line);
            if codex {
                stop_evidence.observe(line);
            }
            if stopped.is_some() || saved_after_input {
                end += line.len() as u64;
                return Ok(());
            }
            if end + line.len() as u64 == input_limit {
                ensure!(
                    hex::encode(queued_prefix.clone().finalize()) == boundary.sha256,
                    QueuedInputUnavailable
                );
            }
        }
        if stopped.is_some() {
            return Ok(());
        }
        if opts.codex_import.max_executions == Some(executions) {
            deferred = true;
            return Ok(());
        }
        let start = end;
        end = end
            .checked_add(line.len() as u64)
            .context("rollout size overflow")?;
        source_hash.update(line);
        if let Some(saved) = saved.filter(|saved| start < saved.bytes) {
            if codex && start == 0 {
                header = Some(serde_json::from_slice(line)?);
            }
            ensure!(
                end <= saved.bytes
                    && (end != saved.bytes
                        || hex::encode(source_hash.clone().finalize()) == saved.sha256),
                "native rollout differs from the saved checkpoint"
            );
            return Ok(());
        }
        let text = std::str::from_utf8(line)?;
        let record: serde_json::Value = serde_json::from_str(text)?;
        if codex && header.is_none() {
            ensure!(
                record["type"] == "session_meta"
                    && record["payload"]["id"].as_str() == Some(source_link.native_thread_id()),
                "unexpected Codex rollout identity"
            );
            if let Some(cwd) = record["payload"]["cwd"].as_str() {
                link.cwd.get_or_insert_with(|| cwd.to_owned());
            }
            snapshot.cwd = link.cwd.clone().unwrap_or_else(|| snapshot.cwd.clone());
            snapshot.code = meta::code_of(Path::new(&snapshot.cwd));
            snapshot.completeness = snapshot.code.as_ref().map(|_| Completeness::Unknown);
            service::protect_metadata(repo.root(), &mut snapshot)?;
            header = Some(record.clone());
        } else if codex {
            ensure!(
                record["type"] != "session_meta",
                "unexpected additional Codex header"
            );
        } else if log.is_empty() && start == 0 {
            snapshot.cwd = link.cwd.clone().unwrap_or_else(|| snapshot.cwd.clone());
            snapshot.code = meta::code_of(Path::new(&snapshot.cwd));
            snapshot.completeness = snapshot.code.as_ref().map(|_| Completeness::Unknown);
            service::protect_metadata(repo.root(), &mut snapshot)?;
        }
        if let Some((expected, rest)) = prefix.split_first() {
            let matches = |line: &str| {
                storage::canonical_event_id(&transcript::wrap_lines(
                    line,
                    &runtime,
                    &snapshot.session,
                )) == *expected
            };
            if !matches(text) {
                let protected = service::protect_import_record(repo.root(), text);
                ensure!(
                    service::passed(&protected) && protected.omitted == 0,
                    "cannot verify projected native evidence at byte {start} ({})",
                    service::reason_name(protected.reason)
                );
                if !matches(&protected.content) {
                    ensure!(
                        codex,
                        "Claude Code source differs from saved evidence at byte {start}"
                    );
                    if start == 0 {
                        match related_header(
                            repo,
                            &tip,
                            expected,
                            &snapshot.session,
                            &protected.content,
                        )? {
                            Some(related) => ensure!(
                                related || (opts.codex_import.explicit_base && !rest.is_empty()),
                                "Codex source differs from published header"
                            ),
                            None => {
                                ensure!(
                                    opts.codex_import.explicit_base
                                        || [
                                            "/payload/id",
                                            "/payload/forked_from_id",
                                            "/payload/history_base/thread_id"
                                        ]
                                        .iter()
                                        .filter_map(|path| record.pointer(path)?.as_str())
                                        .any(|id| archived_instances.iter().any(|old| old == id)),
                                    "Codex source does not identify the projected archive"
                                );
                                projected_prefix = true;
                                return Ok(());
                            }
                        }
                    } else {
                        ensure!(
                            projected_prefix,
                            "Codex source differs from published history at byte {start}"
                        );
                        let content = serde_json::from_str(&protected.content)?;
                        let Some(published) =
                            crate::domain::publication_records::published("codex", &content)
                        else {
                            return Ok(());
                        };
                        ensure!(
                            matches(&serde_json::to_string(&published)?),
                            "Codex source differs from published history at byte {start}"
                        );
                    }
                }
            }
            prefix = rest;
            return Ok(());
        }
        execution.write_all(line)?;
        record_count += 1;
        execution_bytes = execution_bytes
            .checked_add(line.len())
            .context("Codex execution size overflow")?;
        let native_end = boundaries.as_ref().map_or_else(
            || {
                record["type"] == "event_msg"
                    && matches!(
                        record["payload"]["type"].as_str(),
                        Some("task_complete" | "turn_aborted")
                    )
            },
            |boundaries| boundaries.binary_search(&(end as usize)).is_ok(),
        );
        let receipt_end = end == input_limit
            && boundary.is_some_and(|boundary| opts.stop_receipt.as_ref() == Some(boundary));
        if !native_end && !receipt_end {
            return Ok(());
        }
        execution.rewind()?;
        let mut parse_error = None;
        let records = BufReader::new(&mut execution)
            .lines()
            .enumerate()
            .map_while(|(index, line)| {
                match line.map_err(anyhow::Error::from).and_then(|line| {
                    serde_json::from_str::<serde_json::Value>(&line).map_err(anyhow::Error::from)
                }) {
                    Ok(record) => Some((index, record)),
                    Err(error) => {
                        parse_error = Some(error);
                        None
                    }
                }
            });
        let mut ir = if codex {
            codex::parse_settlement_records(
                records,
                if turns == 0 { None } else { header.as_ref() },
                turns != 0,
            )
        } else {
            claude_code::parse_settlement_records(records)
        };
        if let Some(error) = parse_error {
            return Err(error);
        }
        if !codex || receipt_end && !native_end {
            ir.events
                .push(Event::text(EventKind::TurnEnd, "", None).at_line(record_count - 1));
        }
        // At a proven completion the last group is terminal. The turn splitter needs only
        // record coordinates, which map back to the spooled bytes as each record is read.
        let coordinates = "\n".repeat(record_count);
        let chunks = completed_turn_chunks(&coordinates, &ir, &[], turns != 0, None);
        let chunks = without_bookkeeping_only(chunks.iter().collect(), &coordinates, &ir, 0);
        let chunks = one_commit_per_turn(chunks);
        if chunks.is_empty() && turns > 0 {
            execution.seek(std::io::SeekFrom::End(0))?;
            return Ok(());
        }
        ensure!(
            chunks
                .last()
                .is_some_and(|chunk| chunk.end_byte == record_count),
            "streamed save cannot prove a complete user turn at byte {end}"
        );
        execution.rewind()?;
        let mut reader = BufReader::new(&mut execution);
        let mut source = String::new();
        let mut byte = end - execution_bytes as u64;
        let mut index = 0;
        let compact_lines = ir
            .events
            .iter()
            .filter(|event| event.kind.is_compact())
            .filter_map(|event| event.line)
            .collect::<std::collections::HashSet<_>>();
        for chunk in chunks {
            if chunk.user_turn != Some(0) {
                turn_parent = parent.clone();
                let prompt = service::protect_for_commit(
                    Some(repo.root()),
                    &chunk.prompt,
                    Mode::ProtectText,
                )
                .with_context(|| format!("native prompt after turn {turns} at byte {byte}"))?;
                turns = turns.checked_add(1).context("turn count overflow")?;
                let subject = crate::domain::turn::gist_of(&prompt);
                let subject = if subject.is_empty() {
                    format!("agit: turn #{turns}")
                } else {
                    subject
                };
                message =
                    service::protect_for_commit(Some(repo.root()), &subject, Mode::ProtectText)?;
            } else if message.is_empty() {
                message = format!("agit: continue turn #{turns}");
            }
            let mut files = BTreeMap::new();
            while index < chunk.end_byte {
                source.clear();
                ensure!(
                    reader.read_line(&mut source)? != 0,
                    "Codex execution spool ended early"
                );
                let protected =
                    service::protect_import_record(repo.root(), source.trim_ascii_end());
                if !service::passed(&protected) || protected.omitted != 0 {
                    let problem = format!(
                        "privacy projection stopped at turn {turns}, byte {byte} (reason={}, omitted={})",
                        service::reason_name(protected.reason),
                        protected.omitted
                    );
                    ensure!(checkpoint.is_some(), "{problem}");
                    stopped = Some(problem);
                    return Ok(());
                }
                let mut lines = protected.content.lines();
                let line = lines.next().context("privacy projection lost a record")?;
                ensure!(
                    lines.next().is_none(),
                    "privacy projection changed record boundaries at byte {byte}"
                );
                byte += source.len() as u64;
                if compact_lines.contains(&index) {
                    view_start = sequence.len();
                }
                index += 1;
                let wrapped = transcript::wrap_lines(line, &runtime, &snapshot.session);
                ensure!(
                    wrapped.len() <= storage::MAX_EVENT_BYTES
                        && count < storage::MAX_SEQUENCE_EVENTS,
                    "event or sequence exceeds v1 storage limits"
                );
                let id = storage::event_id(&wrapped)?;
                let digest = Sha256::digest(wrapped.as_bytes());
                match candidates.entry(id.clone()) {
                    std::collections::hash_map::Entry::Occupied(previous) => {
                        ensure!(*previous.get() == digest, "event identity collision")
                    }
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(digest);
                        let path = meta::event_path(&id)?;
                        if previous_ids.contains(&id) {
                            repo.git_cat_file_batch(vec![format!("{tip}:{path}")], storage::MAX_EVENT_BYTES, |_, kind, body| {
                            ensure!(kind == "blob" && matches!(body, crate::domain::repo::ObjectBody::Read(bytes) if bytes == wrapped.as_bytes()), "event identity collision");
                            Ok(())
                        })?;
                        } else {
                            files.insert(
                                path,
                                Some(Content::Blob(writer.write(wrapped.as_bytes())?)),
                            );
                        }
                    }
                }
                count += 1;
                sequence.push_str(&id);
                sequence.push('\n');
            }
            snapshot.turn = Some(turns);
            snapshot.baseline_bytes = Some(byte);
            snapshot.milestone = None;
            let mut commit_message = std::borrow::Cow::Borrowed(message.as_str());
            let names_turn = opts.milestone_turn == Some(turns)
                || pending_name.is_some_and(|pending| {
                    named
                        .as_ref()
                        .map_or(byte >= pending.from_bytes, |(ordinal, _)| *ordinal == turns)
                });
            let summary = if opts.milestone_turn.is_some() {
                opts.milestone.as_deref()
            } else {
                pending_name.and_then(|pending| pending.summary.as_deref())
            };
            if names_turn && let Some(summary) = summary {
                let summary =
                    service::protect_for_commit(Some(repo.root()), summary, Mode::ProtectText)?;
                snapshot.milestone = Some(summary.clone());
                commit_message = service::protect_for_commit(
                    Some(repo.root()),
                    &format!("{message}\n\nmilestone: {summary}"),
                    Mode::ProtectText,
                )?
                .into();
            }
            let log_blob = writer.write(sequence.as_bytes())?;
            let view_blob = if view_start == 0 {
                log_blob
            } else {
                writer.write(&sequence.as_bytes()[view_start..])?
            };
            files.insert(meta::LOG_FILE.into(), Some(Content::Blob(log_blob)));
            files.insert(meta::VIEW_FILE.into(), Some(Content::Blob(view_blob)));
            files.insert(
                meta::FILE.into(),
                Some(Content::Bytes(meta::to_text(&snapshot)?.into_bytes())),
            );
            let tree = super::super::plumbing::tree_apply_content(
                repo,
                &parent,
                files.into_iter().collect(),
            )?;
            parent = super::super::plumbing::commit_tree_authored(
                repo,
                &tree,
                &[&turn_parent],
                &commit_message,
                (&author, &email),
                chunk.ended_at,
            )?;
            if names_turn {
                named = Some((turns, parent.clone()));
            }
        }
        checkpoint = Some((end, source_hash.clone(), parent.clone()));
        executions += 1;
        drop(reader);
        execution.set_len(0)?;
        execution.rewind()?;
        record_count = 0;
        execution_bytes = 0;
        Ok(())
    };
    match &mut claude {
        Some(source) => source.visit(save_record)?,
        None => visit(&source_link, save_record)?,
    }
    let tail_substantive = if (!codex && queued.is_some() || name_latest) && !saved_after_input {
        tail_has_conversation(&mut execution, codex, header.as_ref())?
    } else {
        stop_evidence.substantive
    };
    if let Some(boundary) = boundary {
        ensure!(
            end == input_limit && hex::encode(queued_prefix.finalize()) == boundary.sha256,
            QueuedInputUnavailable
        );
    }
    if saved_after_input {
        ensure!(known_input.is_some(), QueuedInputUnavailable);
        if let Some((_, request)) = &mut queued {
            request.saving(Some(&tip), true)?;
        }
        return Ok(ExitCode::Ok);
    }
    ensure!(
        prefix.is_empty(),
        "native source is shorter than the published history"
    );
    if let Some(wanted) = opts.milestone_turn
        && named.as_ref().is_none_or(|(ordinal, _)| *ordinal != wanted)
    {
        ui::error(&format!(
            "turn #{wanted} is not among the turns this settlement lands"
        ));
        return Ok(ExitCode::Usage);
    }
    if !log.is_empty() {
        ensure!(
            saved.is_none_or(|saved| end >= saved.bytes),
            "native rollout is shorter than its saved checkpoint"
        );
        if checkpoint.is_none() {
            if let Some((_, request)) = &mut queued {
                ensure!(
                    known_input.is_some() || !tail_substantive,
                    QueuedInputUnavailable
                );
                request.saving(Some(&tip), true)?;
            }
            if name_latest {
                let claim =
                    std::fs::read(link::link_path(store, &link.source, &link.session_id)).ok();
                if tail_substantive || deferred {
                    return wait_for_turn(
                        store,
                        repo,
                        link,
                        &claim,
                        opts,
                        observed_bytes,
                        opts.quiet,
                    );
                }
                let metadata =
                    meta::read_at_ref_result(repo, &tip)?.context("saved turn has no metadata")?;
                return name_saved_turn(
                    store,
                    repo,
                    branch,
                    link,
                    &claim,
                    opts,
                    NamedTurn {
                        tip: &tip,
                        turn: turns,
                        metadata: &metadata,
                        owner,
                    },
                    opts.quiet,
                );
            }
            ui::success(&format!(
                "already saved on {branch}; no new completed turns"
            ));
            return Ok(ExitCode::Ok);
        }
    }
    if checkpoint.is_none() && name_latest && (tail_substantive || deferred) {
        let claim = std::fs::read(link::link_path(store, &link.source, &link.session_id)).ok();
        return wait_for_turn(store, repo, link, &claim, opts, observed_bytes, opts.quiet);
    }
    let (bytes, prefix_hash, mut parent) =
        checkpoint.context("streamed save found no complete turn")?;
    if let Some((_, request)) = &mut queued {
        ensure!(
            bytes == input_limit || !tail_substantive,
            QueuedInputUnavailable
        );
        request.saving(Some(&tip), false)?;
    }
    if opts.code {
        let repository = link.agent.as_deref().context("session has no repository")?;
        let target = format!(
            "{}/{repository}@{branch}",
            link.owner.as_deref().unwrap_or(owner)
        );
        let Some(anchored) = anchor_code(repo, &target, &parent, (&author, &email))? else {
            return Ok(ExitCode::Precondition);
        };
        if let Some((_, named_commit)) = named.as_mut()
            && *named_commit == parent
        {
            *named_commit = anchored.clone();
        }
        parent = anchored;
    }
    let wait_for_name = name_latest && (tail_substantive || deferred || stopped.is_some());
    if name_latest && !wait_for_name {
        if let Some(summary) = opts.milestone.as_deref() {
            parent =
                annotate_milestone(repo, &parent, summary, (&author, &email), opts.historical)?;
        }
        named = Some((turns, parent.clone()));
    }
    if named.is_some() {
        link.pending_milestone = None;
    } else if wait_for_name {
        let summary = opts
            .milestone
            .as_deref()
            .map(|summary| {
                service::protect_for_commit(Some(repo.root()), summary, Mode::ProtectText)
            })
            .transpose()?;
        link.pending_milestone = Some(link::PendingMilestone {
            summary,
            tag: opts.tag.clone(),
            from_bytes: observed_bytes as u64,
        });
    }
    super::super::plumbing::update_branch_cas_and_refresh(repo, branch, &parent, &tip, false)?;
    link.settled_at = Some(chrono::Utc::now().timestamp());
    if let Some(previous) = link.native_checkpoint.take() {
        link.retain_settled_prefix(previous);
    }
    link.native_continuation = None;
    link.native_checkpoint = Some(link::NativeCheckpoint {
        tip: parent,
        bytes,
        sha256: hex::encode(prefix_hash.finalize()),
    });
    link::write_settled(store, &link)?;
    if let Some((_, named_commit)) = named
        && let Some(tag) = requested_tag.as_deref()
    {
        repo.git(&["tag", tag, &named_commit])?;
    }
    if let Some(problem) = stopped {
        return Err(CheckpointedImport(problem, bytes).into());
    }
    if deferred {
        ui::hint(
            "execution limit reached. Repeat import on this branch to continue from its checkpoint",
        );
    }
    ui::success(&format!(
        "settled {turns} turns ({count} records) on {branch}"
    ));
    Ok(ExitCode::Ok)
}

/// Add the checkout observation to the last, still unpublished turn. Its parent and event tree
/// remain those proved by settlement.
fn anchor_code(
    repo: &Repo,
    target: &str,
    turn: &str,
    author: (&str, &str),
) -> crate::Result<Option<String>> {
    let cwd = std::env::current_dir()?;
    let directory = cwd.to_string_lossy();
    let code = match code_commit(&directory, target)? {
        CodeCommit::Anchored(code, complete) => Some((code, complete)),
        CodeCommit::Skipped => None,
        CodeCommit::Untracked(paths) => {
            refuse_untracked_code_paths(&directory, &paths);
            return Ok(None);
        }
    };
    let mut snapshot =
        meta::read_at_ref_result(repo, turn)?.context("unsaved turn has no metadata")?;
    snapshot.cwd_state = meta::cwd_state_of(&cwd);
    let anchor = code.as_ref().map(|(anchor, _)| anchor.clone());
    snapshot.code = anchor.clone().or_else(|| meta::code_of(&cwd));
    snapshot.completeness = code.map(|(_, complete)| complete).or_else(|| {
        snapshot.code.as_ref().map(|_| {
            if cwd_state_is_dirty(snapshot.cwd_state.as_ref()) {
                Completeness::Partial
            } else {
                Completeness::Exact
            }
        })
    });
    service::protect_metadata(repo.root(), &mut snapshot)?;
    let tree = super::super::plumbing::tree_apply_owned(
        repo,
        turn,
        vec![(
            meta::FILE.into(),
            Some(meta::to_text(&snapshot)?.into_bytes()),
        )],
    )?;
    let parents = repo.git(&["show", "-s", "--format=%P", turn])?;
    let parents = parents.split_ascii_whitespace().collect::<Vec<_>>();
    let mut message = repo.git(&["show", "-s", "--format=%B", turn])?;
    if let Some(anchor) = anchor {
        message.push_str(&format!("\n\ncode: {anchor}"));
    }
    let message = service::protect_for_commit(Some(repo.root()), &message, Mode::ProtectText)?;
    super::super::plumbing::commit_tree_authored(repo, &tree, &parents, &message, author, None)
        .map(Some)
}

fn annotate_milestone(
    repo: &Repo,
    turn: &str,
    summary: &str,
    author: (&str, &str),
    historical: bool,
) -> crate::Result<String> {
    let mut snapshot =
        meta::read_at_ref_result(repo, turn)?.context("unsaved turn has no metadata")?;
    snapshot.milestone = Some(summary.to_owned());
    service::protect_metadata(repo.root(), &mut snapshot)?;
    let tree = super::super::plumbing::tree_apply_owned(
        repo,
        turn,
        vec![(
            meta::FILE.into(),
            Some(meta::to_text(&snapshot)?.into_bytes()),
        )],
    )?;
    let parents = repo.git(&["show", "-s", "--format=%P", turn])?;
    let parents = parents.split_ascii_whitespace().collect::<Vec<_>>();
    let message = repo.git(&["show", "-s", "--format=%B", turn])?;
    let summary = snapshot.milestone.as_deref().unwrap_or_default();
    let message = service::protect_for_commit(
        Some(repo.root()),
        &format!("{message}\n\nmilestone: {summary}"),
        Mode::ProtectText,
    )?;
    let authored_at = if historical {
        Some(repo.git(&["show", "-s", "--format=%at", turn])?.parse()?)
    } else {
        None
    };
    super::super::plumbing::commit_tree_authored(
        repo,
        &tree,
        &parents,
        &message,
        author,
        authored_at,
    )
}

fn related_header(
    repo: &Repo,
    tip: &str,
    id: &str,
    session: &str,
    incoming: &str,
) -> crate::Result<Option<bool>> {
    let ids = [id];
    let sizes = storage::local_event_sizes(repo.root(), tip, &ids)?;
    let mut matches = Some(false);
    storage::for_each_local_event(repo.root(), tip, &ids, &sizes, |_, line| {
        let envelope = storage::parse_authenticated_envelope(line)?;
        let mut record: serde_json::Value = serde_json::from_str(incoming)?;
        ensure!(
            envelope.session_id == session && envelope.source == "codex",
            "invalid Codex prefix envelope"
        );
        if envelope.content["type"] != "session_meta" {
            matches = None;
        } else if let Some(parent) = envelope
            .content
            .pointer("/payload/id")
            .and_then(|id| id.as_str())
        {
            let declared = ["/payload/forked_from_id", "/payload/history_base/thread_id"]
                .iter()
                .any(|path| record.pointer(path).and_then(|id| id.as_str()) == Some(parent));
            record["payload"]["id"] = serde_json::Value::String(parent.to_owned());
            matches = Some(declared || record == envelope.content);
        }
        Ok(())
    })?;
    Ok(matches)
}

/// Keep the source descriptor and validate its identity across both passes, including when
/// the application replaces the path while saving.
struct ClaudeRollout {
    path: std::path::PathBuf,
    opened: std::fs::Metadata,
    reader: BufReader<std::io::Take<std::fs::File>>,
    length: usize,
    boundaries: Vec<usize>,
}

impl ClaudeRollout {
    fn at(link: &Link, boundary: Option<usize>) -> crate::Result<Self> {
        ensure!(
            link.source == "claude-code" && link.native_binding.is_none(),
            "unsupported streamed runtime"
        );
        let path = link
            .resolve()
            .context("cannot locate the Claude Code rollout")?;
        let (file, opened) = native_snapshot::open_unchanged(&path, |_| Ok(()))?;
        let length = usize::try_from(opened.len())?;
        let limit = boundary.unwrap_or(length);
        ensure!(limit <= length, QueuedInputUnavailable);
        Ok(Self {
            path,
            opened,
            reader: BufReader::new(file.take(limit as u64)),
            length: limit,
            boundaries: Vec::new(),
        })
    }

    fn open(link: &Link, completed_only: bool, boundary: Option<usize>) -> crate::Result<Self> {
        let mut source = Self::at(link, boundary)?;
        let mut line = Vec::new();
        let mut end = 0usize;
        let mut identity = false;
        let mut error = None;
        let records = std::iter::from_fn(|| {
            let next = (|| -> crate::Result<_> {
                let bytes = source.read_record(&mut line)?;
                if bytes == 0 {
                    return Ok(None);
                }
                end = end
                    .checked_add(bytes)
                    .context("native source position overflow")?;
                let value: serde_json::Value = serde_json::from_slice(&line)?;
                identity |= value["sessionId"].as_str() == Some(link.native_thread_id());
                Ok(Some((end, value)))
            })();
            match next {
                Ok(record) => record,
                Err(problem) => {
                    error = Some(problem);
                    None
                }
            }
        });
        source.boundaries = claude_code::execution_boundaries(records, completed_only);
        if let Some(error) = error {
            return Err(error);
        }
        ensure!(
            identity,
            "Claude Code rollout does not identify the claimed session"
        );
        source.verify(end)?;
        let file = source.reader.into_inner().into_inner();
        let mut file = file;
        file.rewind()?;
        source.reader = BufReader::new(file.take(source.length as u64));
        Ok(source)
    }

    fn verify(&self, bytes: usize) -> crate::Result<()> {
        ensure!(bytes == self.length, native_snapshot::Unavailable::Changed);
        native_snapshot::verify_unchanged(
            self.reader.get_ref().get_ref(),
            &self.path,
            &self.opened,
        )?;
        Ok(())
    }

    fn read_record(&mut self, line: &mut Vec<u8>) -> crate::Result<usize> {
        line.clear();
        let bytes = (&mut self.reader)
            .take(storage::MAX_EVENT_BYTES as u64 + 1)
            .read_until(b'\n', line)?;
        ensure!(
            bytes <= storage::MAX_EVENT_BYTES,
            "Claude Code rollout record exceeds the event size budget"
        );
        ensure!(
            bytes == 0 || line.ends_with(b"\n"),
            native_snapshot::Unavailable::Incomplete
        );
        Ok(bytes)
    }

    fn visit(&mut self, mut emit: impl FnMut(&[u8]) -> crate::Result<()>) -> crate::Result<()> {
        let mut line = Vec::new();
        let mut end = 0usize;
        loop {
            let bytes = self.read_record(&mut line)?;
            if bytes == 0 {
                break;
            }
            end = end
                .checked_add(bytes)
                .context("native source position overflow")?;
            emit(&line)?;
        }
        self.verify(end)
    }
}

fn tail_has_conversation(
    execution: &mut std::fs::File,
    codex: bool,
    header: Option<&serde_json::Value>,
) -> crate::Result<bool> {
    execution.rewind()?;
    for line in BufReader::new(execution).lines() {
        let record = serde_json::from_str(&line?)?;
        let parsed = if codex {
            codex::parse_settlement_records([(0, record)], header, true)
        } else {
            claude_code::parse_settlement_records([(0, record)])
        };
        if parsed
            .events
            .iter()
            .any(|event| crate::adapter::is_conversation(event.kind))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn observe_claude(link: &Link, retain_source: bool) -> crate::Result<ObservedStop> {
    let mut source = ClaudeRollout::at(link, None)?;
    let mut spool = retain_source.then(tempfile::tempfile).transpose()?;
    let mut hash = Sha256::new();
    let mut bytes = 0usize;
    let mut id = None;
    let mut cwd = None;
    source.visit(|line| {
        bytes = bytes
            .checked_add(line.len())
            .context("native source position overflow")?;
        hash.update(line);
        if id.is_none() || cwd.is_none() {
            let record: serde_json::Value = serde_json::from_slice(line)?;
            if id.is_none() {
                id = record["sessionId"]
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned);
            }
            if cwd.is_none() {
                cwd = record["cwd"]
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned);
            }
        }
        if let Some(spool) = &mut spool {
            spool.write_all(line)?;
        }
        Ok(())
    })?;
    ensure!(
        id.as_deref() == Some(link.native_thread_id()),
        "unexpected Claude Code rollout identity"
    );
    let identity = serde_json::to_vec(&serde_json::json!({"sessionId": id, "cwd": cwd}))?;
    Ok(ObservedStop {
        path: source.path.canonicalize()?,
        boundary: StopReceipt {
            bytes,
            sha256: hex::encode(hash.finalize()),
        },
        completion: None,
        identity,
        spool,
    })
}

fn visit(link: &Link, emit: impl FnMut(&[u8]) -> crate::Result<()>) -> crate::Result<()> {
    #[cfg(feature = "rc")]
    if link.native_binding.is_some() {
        return link.visit_bound_rollout(emit);
    }
    ensure!(
        link.native_binding.is_none(),
        "bound Codex source is unavailable"
    );
    let path = link.resolve().context("cannot locate the Codex rollout")?;
    codex::lineage_stream::visit(
        &native_snapshot::source_at("codex", &link.session_id, path)?,
        emit,
    )
}
