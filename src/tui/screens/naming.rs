//! The naming inbox: decide which unclaimed runtime sessions enter version control.
//!
//! The screen owns only the decision. Adoption suspends the terminal and goes through
//! [`crate::commands::import`], while ignore persists through [`crate::domain::link`]. Skip is
//! deliberately process-local: it moves on for this visit without making a future decision for
//! the user.
//!
//! # Rendering collected rows
//!
//! Candidates come from the Sessions screen's bounded discovery, and repositories come from the
//! same batched scan as `agit new`. Rendering does not reopen native content. Adoption delegates
//! the complete selected source read to `import` after explicit submission.

use super::{repos, sessions};
use crate::domain::store::Store;
use crate::tui::widgets;
use crate::ui::theme;
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::{List, ListItem, ListState, Paragraph, Wrap};
use std::collections::HashSet;
use std::io::Write as _;
use std::path::Path;

/// A runtime session's complete store identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Identity {
    pub runtime: String,
    pub session_id: String,
}

impl Identity {
    fn of(row: &sessions::Row) -> Option<Identity> {
        Some(Identity {
            runtime: row.runtime.clone(),
            session_id: row.session_id.clone()?,
        })
    }
}

/// The arguments selected in the inbox. Execution stays outside the alternate screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportChoice {
    pub identity: Identity,
    pub slug: String,
    pub branch: String,
}

impl ImportChoice {
    fn args(&self) -> crate::commands::import::Args {
        crate::commands::import::Args {
            session: Some(self.identity.session_id.clone()),
            bundle: None,
            name: None,
            from: Some(self.identity.runtime.clone()),
            link_only: false,
            repo: Some(format!("{}@{}", self.slug, self.branch)),
            branch: None,
            onto: None,
            propose_lineage: false,
            independent: false,
            max_executions: None,
            privacy: false,
            milestone: None,
            milestone_turn: None,
            project_capture: false,
        }
    }
}

/// One exit from the inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Adopt(ImportChoice),
    /// Every remaining item was skipped for this visit.
    Done,
    Projects,
    Runtimes,
    /// Quit the resident TUI entirely.
    Quit,
}

/// Whether the current rows contain a naming decision that has not been deferred in this visit.
pub fn has_pending(rows: &[sessions::Row], deferred: &HashSet<Identity>) -> bool {
    rows.iter().any(|row| {
        row.badge == sessions::Badge::Unnamed
            && Identity::of(row).is_some_and(|id| !deferred.contains(&id))
    })
}

/// Run one inbox pass. Persistent ignores are written immediately; adoption returns to the
/// resident shell so it can suspend the terminal before invoking the command layer.
pub fn run(
    rows: &[sessions::Row],
    cwd: &Path,
    deferred: &mut HashSet<Identity>,
    focus: Option<&Identity>,
) -> crate::Result<Outcome> {
    crate::telemetry::measure(crate::telemetry::Operation::TuiNaming, || {
        run_telemetry_inner(rows, cwd, deferred, focus)
    })
}

fn run_telemetry_inner(
    rows: &[sessions::Row],
    cwd: &Path,
    deferred: &mut HashSet<Identity>,
    focus: Option<&Identity>,
) -> crate::Result<Outcome> {
    let repos = repos::collect(crate::commands::new::DEFAULT_FROM);
    let preferred = crate::commands::context::repo_for(cwd).ok();
    let repo_index = preferred
        .as_deref()
        .and_then(|slug| repos.iter().position(|repo| repo.slug() == slug))
        .unwrap_or(0);
    run_loop(rows, &repos, repo_index, deferred, focus)
}

/// Run the selected import on the normal screen, then wait before taking the terminal back.
pub fn execute_import(
    guard: &mut crate::tui::term::Guard,
    choice: &ImportChoice,
) -> crate::Result<crate::ExitCode> {
    guard.suspend()?;
    let outcome = crate::commands::import::run(choice.args());
    let waited = wait_for_return();
    widgets::refresh_rc_status();
    let resumed = guard.resume();
    // Terminal restoration wins over command propagation: if taking the terminal back fails,
    // continuing the resident loop would draw into an ordinary screen in an unknown mode.
    resumed?;
    waited?;
    outcome
}

fn wait_for_return() -> crate::Result<()> {
    print!("\npress Enter to return to agit.");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(())
}

fn candidates<'a>(
    rows: &'a [sessions::Row],
    deferred: &HashSet<Identity>,
) -> Vec<&'a sessions::Row> {
    rows.iter()
        .filter(|row| row.badge == sessions::Badge::Unnamed)
        .filter(|row| Identity::of(row).is_some_and(|id| !deferred.contains(&id)))
        .collect()
}

fn validate(
    candidate: &sessions::Row,
    repo: Option<&repos::Row>,
    branch: &str,
) -> Result<ImportChoice, String> {
    if candidate.ambiguous {
        return Err("this runtime id has multiple indexed sources; inspect the runtime sources before importing it.".into());
    }
    if candidate.live {
        return Err(
            "this session still looks active. exit it in its own terminal before adopting it."
                .into(),
        );
    }
    let repo = repo.ok_or_else(|| {
        "there is no local agit repo to adopt into. quit and run `agit init <name>` first."
            .to_string()
    })?;
    let branch = branch.trim();
    if branch.is_empty() {
        return Err("type a branch name first.".into());
    }
    crate::domain::repo::valid_branch_name(branch).map_err(|error| format!("{error:#}"))?;
    let slug = repo.slug();
    crate::commands::target::branch_only(&format!("{slug}@{branch}"))
        .map_err(|error| crate::commands::terminal_error_message(&error))?;
    if repo.branches.iter().any(|existing| existing == branch) {
        return Err(format!(
            "`{branch}` already exists in {} — choose a new session branch.",
            slug
        ));
    }
    Ok(ImportChoice {
        identity: Identity::of(candidate)
            .ok_or_else(|| "this row has no runtime session identity.".to_string())?,
        slug,
        branch: branch.to_string(),
    })
}

fn run_loop(
    rows: &[sessions::Row],
    repos: &[repos::Row],
    mut repo_index: usize,
    deferred: &mut HashSet<Identity>,
    focus: Option<&Identity>,
) -> crate::Result<Outcome> {
    let mut term = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    term.clear()?;
    let mut state = ListState::default();
    let initial = candidates(rows, deferred);
    let selected = focus
        .and_then(|wanted| {
            initial
                .iter()
                .position(|row| Identity::of(row).as_ref() == Some(wanted))
        })
        .unwrap_or(0);
    state.select((!initial.is_empty()).then_some(selected));
    if !repos.is_empty() {
        repo_index %= repos.len();
    }
    let mut branch = String::new();
    let mut editing = false;
    let mut notice: Option<String> = None;

    loop {
        let view = candidates(rows, deferred);
        if view.is_empty() {
            return Ok(Outcome::Done);
        }
        if state.selected().unwrap_or(0) >= view.len() {
            state.select(Some(view.len() - 1));
        }
        let repo = (!repos.is_empty()).then(|| &repos[repo_index]);
        let mut page_area = Rect::default();
        term.draw(|frame| {
            page_area = draw(
                frame,
                &view,
                &mut state,
                repo,
                &branch,
                editing,
                notice.as_deref(),
            );
        })?;

        let Some(key) = crate::tui::term::next_key()? else {
            continue;
        };
        notice = None;
        if editing {
            match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(Outcome::Quit);
                }
                KeyCode::Esc => editing = false,
                KeyCode::Backspace => {
                    branch.pop();
                }
                KeyCode::Enter => {
                    let candidate = state.selected().and_then(|index| view.get(index)).copied();
                    let Some(candidate) = candidate else { continue };
                    match validate(candidate, repo, &branch) {
                        Ok(choice) => return Ok(Outcome::Adopt(choice)),
                        Err(error) => notice = Some(error),
                    }
                }
                KeyCode::Char(ch)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    branch.push(ch);
                }
                _ => {}
            }
            continue;
        }

        let n = view.len();
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(Outcome::Quit),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Ok(Outcome::Quit);
            }
            KeyCode::PageDown | KeyCode::PageUp => {
                let heights: Vec<_> = view
                    .iter()
                    .map(|row| row_lines(row, page_area).len())
                    .collect();
                state.select(widgets::page_selection(
                    state.selected(),
                    &heights,
                    page_area.height.saturating_sub(2) as usize,
                    key.code == KeyCode::PageDown,
                ));
                branch.clear();
            }
            KeyCode::Char('a') => return Ok(Outcome::Projects),
            KeyCode::Char('r') => return Ok(Outcome::Runtimes),
            KeyCode::Down | KeyCode::Char('j') => {
                let index = state.selected().unwrap_or(0);
                state.select(Some((index + 1).min(n - 1)));
                branch.clear();
            }
            KeyCode::Up | KeyCode::Char('k') => {
                let index = state.selected().unwrap_or(0);
                state.select(Some(index.saturating_sub(1)));
                branch.clear();
            }
            KeyCode::Tab if !repos.is_empty() => {
                repo_index = (repo_index + 1) % repos.len();
            }
            KeyCode::BackTab if !repos.is_empty() => {
                repo_index = repo_index.checked_sub(1).unwrap_or(repos.len() - 1);
            }
            KeyCode::Char('e') => editing = true,
            KeyCode::Enter => {
                if branch.is_empty() {
                    editing = true;
                    continue;
                }
                let candidate = state.selected().and_then(|index| view.get(index)).copied();
                let Some(candidate) = candidate else { continue };
                match validate(candidate, repo, &branch) {
                    Ok(choice) => return Ok(Outcome::Adopt(choice)),
                    Err(error) => notice = Some(error),
                }
            }
            KeyCode::Char('s') => {
                if let Some(identity) = state
                    .selected()
                    .and_then(|index| view.get(index))
                    .and_then(|row| Identity::of(row))
                {
                    deferred.insert(identity);
                    branch.clear();
                }
            }
            KeyCode::Char('x') => {
                let selected = state.selected().and_then(|index| view.get(index)).copied();
                let Some(candidate) = selected else { continue };
                let Some(identity) = Identity::of(candidate) else {
                    notice = Some("this row has no runtime session identity.".into());
                    continue;
                };
                let store = Store::open_or_init();
                match store.and_then(|store| ignore_candidate(&store, candidate)) {
                    Ok(_) => {
                        deferred.insert(identity);
                        branch.clear();
                    }
                    Err(error) => notice = Some(format!("cannot ignore this session: {error:#}")),
                }
            }
            _ => {}
        }
    }
}

fn ignore_candidate(store: &Store, candidate: &sessions::Row) -> crate::Result<()> {
    anyhow::ensure!(
        !candidate.ambiguous,
        "this runtime id has multiple indexed sources; no single session can be ignored."
    );
    let identity = Identity::of(candidate)
        .ok_or_else(|| anyhow::anyhow!("this row has no runtime session identity."))?;
    crate::domain::link::dismiss_naming(
        store,
        &identity.runtime,
        &identity.session_id,
        candidate.cwd.as_deref().map(Path::new),
    )?;
    Ok(())
}

fn draw(
    frame: &mut Frame,
    view: &[&sessions::Row],
    state: &mut ListState,
    repo: Option<&repos::Row>,
    branch: &str,
    editing: bool,
    notice: Option<&str>,
) -> Rect {
    let panes = widgets::layout(frame.area());
    widgets::render_status(
        frame,
        panes.status,
        &widgets::Status {
            title: "agit name".into(),
            identity: crate::infra::credentials::current_user()
                .map(|user| format!("{user} @ {}", crate::infra::config::hub_url())),
            rc_online: None,
            counters: widgets::Counters {
                unnamed: view.len(),
            },
        },
    );
    let mut list_area = widgets::list_area_with_notice(frame, panes, notice);
    if panes.detail.is_none() {
        let rows = Layout::vertical([Constraint::Min(3), Constraint::Length(4)]).split(list_area);
        list_area = rows[0];
        let width = rows[1].width.saturating_sub(2) as usize;
        let repo = repo
            .map(|repo| repo.slug())
            .unwrap_or_else(|| "no local repo".into());
        let branch = if branch.is_empty() && !editing {
            "<Enter to type>".into()
        } else if !editing {
            widgets::truncate_cols(branch, width.saturating_sub(7))
        } else {
            widgets::draft_tail(branch, width.saturating_sub(7))
        };
        frame.render_widget(
            Paragraph::new(vec![
                widgets::clamp_line(Line::from(format!("repo   {repo}")), width),
                Line::from(format!("branch {branch}")),
            ])
            .block(widgets::pane("adopt")),
            rows[1],
        );
    }
    let items: Vec<ListItem> = view
        .iter()
        .map(|row| ListItem::new(row_lines(row, list_area)))
        .collect();
    frame.render_stateful_widget(
        List::new(items)
            .block(widgets::pane(&format!("sessions to name ({})", view.len())))
            .highlight_style(theme::selected())
            .highlight_symbol("▸ "),
        list_area,
        state,
    );

    if let Some(area) = panes.detail {
        let selected = state.selected().and_then(|index| view.get(index)).copied();
        frame.render_widget(
            Paragraph::new(detail_text(selected, repo, branch, editing, notice))
                .block(widgets::pane("adopt"))
                .wrap(Wrap { trim: false }),
            area,
        );
    }
    widgets::render_footer(
        frame,
        panes.footer,
        if editing {
            "type branch   enter adopt   esc stop editing"
        } else if panes.detail.is_none() {
            "enter name · s skip · a projects · r runtime · tab repo · q quit"
        } else {
            "enter name   s skip   a projects   r runtime   tab repo   x ignore   q quit"
        },
    );
    list_area
}

fn row_lines(row: &sessions::Row, area: Rect) -> Vec<Line<'static>> {
    let width = area.width.saturating_sub(4) as usize;
    let id = row
        .session_id
        .as_deref()
        .map(crate::domain::link::short)
        .unwrap_or_default();
    let active = crate::ui::ago(row.last_active);
    // A native name leads; the runtime and id then move next to the project so the row a
    // user recognizes is also the one `agit import <id>` names.
    let (lead, detail) = match &row.title {
        Some(title) => (title.clone(), format!("{}  {id} · ", row.runtime)),
        None => (format!("{}  {id}", row.runtime), String::new()),
    };
    let lead = widgets::truncate_cols(&lead, width.saturating_sub(widgets::cols(&active) + 2));
    let mut lines = vec![widgets::clamp_line(
        Line::from(format!("{lead}  {active}")),
        width,
    )];
    lines.push(widgets::clamp_line(
        Line::from(Span::styled(
            format!(
                "  {detail}{}",
                super::selector::project_label(row.cwd.as_deref())
            ),
            theme::muted(),
        )),
        width,
    ));
    if let Some(gist) = &row.gist {
        lines.push(widgets::clamp_line(
            Line::from(Span::styled(format!("  {gist}"), theme::muted())),
            width,
        ));
    }
    // A ListItem must fit the inner viewport or the selected row disappears entirely.
    // Keep identity before project and preview when the destination pane leaves less space.
    lines.truncate(area.height.saturating_sub(2) as usize);
    lines
}

fn detail_text(
    row: Option<&sessions::Row>,
    repo: Option<&repos::Row>,
    branch: &str,
    editing: bool,
    notice: Option<&str>,
) -> String {
    let Some(row) = row else {
        return "no session is waiting for a name.".into();
    };
    let mut out = String::new();
    if let Some(notice) = notice {
        out.push_str(notice);
        out.push_str("\n\n");
    }
    out.push_str(&format!("runtime  {}\n", row.runtime));
    if let Some(title) = &row.title {
        out.push_str(&format!("name     {title}\n"));
    }
    out.push_str(&format!(
        "project  {}\n",
        super::selector::project_label(row.cwd.as_deref())
    ));
    if let Some(id) = &row.session_id {
        out.push_str(&format!("session  {}\n", crate::domain::link::short(id)));
    }
    out.push_str(&format!("active   {}\n", crate::ui::ago(row.last_active)));
    if let Some(gist) = &row.gist {
        out.push_str(&format!("\n{gist}\n"));
    }
    out.push('\n');
    match repo {
        Some(repo) => {
            out.push_str(&format!("repo     {}  (Tab changes repo)\n", repo.slug()));
            if repo.read_only {
                out.push_str("         read-only checkout\n");
            }
        }
        None => out.push_str("repo     no local agit repo\n"),
    }
    let cursor = if editing { "_" } else { "" };
    out.push_str(&format!(
        "branch   {}{cursor}\n",
        if branch.is_empty() {
            "<press Enter to type>"
        } else {
            branch
        }
    ));
    if row.live {
        out.push_str("\nthis session still looks active; adoption waits until it exits.\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn session(runtime: &str, id: &str, live: bool) -> sessions::Row {
        sessions::Row {
            ambiguous: false,
            cwd: Some("/work".into()),
            here: true,
            badge: sessions::Badge::Unnamed,
            slug: None,
            branch: None,
            runtime: runtime.into(),
            session_id: Some(id.into()),
            gist: Some("fix the retry path".into()),
            title: None,
            last_active: SystemTime::UNIX_EPOCH + Duration::from_secs(10),
            live,
        }
    }

    fn repo(branches: &[&str]) -> repos::Row {
        repos::Row {
            source: repos::Source::Local,
            owner: "nana".into(),
            name: "payments".into(),
            path: "/repo".into(),
            sessions: branches.len(),
            from_ref: "main".into(),
            from_line: Some(crate::domain::meta::Line::File),
            branches: branches.iter().map(|branch| (*branch).into()).collect(),
            read_only: false,
        }
    }

    #[test]
    fn ignore_keeps_the_selected_project_and_preserves_a_concurrent_claim() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("store"));
        let selected = directory.path().join("selected-project");
        let mut row = session("codex", "other-project", false);
        row.cwd = Some(selected.to_string_lossy().into_owned());
        ignore_candidate(&store, &row).unwrap();
        let ignored = crate::domain::link::get(&store, "codex", "other-project").unwrap();
        assert_eq!(ignored.cwd.as_deref(), selected.to_str());
        assert!(ignored.naming_ignored);
        assert!(ignored.agent.is_none());

        row.session_id = Some("unknown-project".into());
        row.cwd = None;
        ignore_candidate(&store, &row).unwrap();
        assert!(
            crate::domain::link::get(&store, "codex", "unknown-project")
                .unwrap()
                .cwd
                .is_none()
        );

        let mut claimed = crate::domain::link::Link::new("codex", "claimed", Some(&selected));
        claimed.agent = Some("qa".into());
        claimed.branch = Some("work".into());
        crate::domain::link::write(&store, &claimed).unwrap();
        row.session_id = Some("claimed".into());
        ignore_candidate(&store, &row).unwrap();
        let current = crate::domain::link::get(&store, "codex", "claimed").unwrap();
        assert_eq!(current.cwd, claimed.cwd);
        assert_eq!(current.agent, claimed.agent);
        assert_eq!(current.branch, claimed.branch);
        assert!(!current.naming_ignored);
    }

    #[test]
    fn naming_refuses_duplicate_sources_even_when_an_empty_copy_is_hidden() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("store"));
        let input = sessions::Input {
            cwd: "/work".into(),
            all_projects: true,
            seen: [
                ("claude-code", true),
                ("claude-code", false),
                ("codex", true),
            ]
            .into_iter()
            .map(|(runtime, worth_naming)| sessions::Seen {
                runtime: runtime.into(),
                id: "same-id".into(),
                cwd: Some("/work".into()),
                mtime: SystemTime::UNIX_EPOCH,
                gist: None,
                title: None,
                worth_naming,
            })
            .collect(),
            ..Default::default()
        };
        let rows = sessions::assemble(&input, SystemTime::UNIX_EPOCH + Duration::from_secs(1000));
        assert_eq!(rows.len(), 2);
        let ambiguous = rows
            .iter()
            .find(|row| row.runtime == "claude-code")
            .unwrap();
        assert!(validate(ambiguous, Some(&repo(&[])), "fresh").is_err());
        assert!(ignore_candidate(&store, ambiguous).is_err());
        assert!(!store.root().exists());
        let unique = rows.iter().find(|row| row.runtime == "codex").unwrap();
        assert_eq!(
            validate(unique, Some(&repo(&[])), "fresh")
                .unwrap()
                .identity
                .runtime,
            "codex"
        );
    }

    #[test]
    fn skip_is_local_to_one_visit_and_runtime_is_part_of_identity() {
        let rows = vec![
            session("codex", "same", false),
            session("claude-code", "same", false),
        ];
        let mut deferred = HashSet::new();
        deferred.insert(Identity {
            runtime: "codex".into(),
            session_id: "same".into(),
        });

        let visible = candidates(&rows, &deferred);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].runtime, "claude-code");
        assert!(has_pending(&rows, &deferred));
        deferred.clear();
        assert_eq!(candidates(&rows, &deferred).len(), 2);
    }

    #[test]
    fn adoption_preserves_runtime_and_uses_the_complete_destination() {
        let choice = validate(
            &session("codex", "ABC", false),
            Some(&repo(&[])),
            "retry-fix",
        )
        .unwrap();
        let args = choice.args();
        assert_eq!(args.session.as_deref(), Some("ABC"));
        assert_eq!(args.from.as_deref(), Some("codex"));
        assert_eq!(args.repo.as_deref(), Some("nana/payments@retry-fix"));
        assert!(args.name.is_none());
        assert!(args.branch.is_none());
    }

    #[test]
    fn adoption_blocks_active_invalid_and_existing_branches() {
        let target = repo(&["taken"]);
        assert!(validate(&session("codex", "A", true), Some(&target), "fresh").is_err());
        assert!(validate(&session("codex", "A", false), Some(&target), "agit-version").is_err());
        assert!(validate(&session("codex", "A", false), Some(&target), "topic#2").is_err());
        let duplicate =
            validate(&session("codex", "A", false), Some(&target), "taken").unwrap_err();
        assert!(duplicate.contains("already exists"), "{duplicate}");
    }

    #[test]
    fn the_frame_exposes_all_three_decisions_and_the_destination() {
        use ratatui::backend::TestBackend;
        let rows = [session("codex", "ABC", false)];
        let view = vec![&rows[0]];
        let target = repo(&[]);
        let mut state = ListState::default();
        state.select(Some(0));
        let mut term = Terminal::new(TestBackend::new(110, 14)).unwrap();
        term.draw(|frame| {
            draw(
                frame,
                &view,
                &mut state,
                Some(&target),
                "retry-fix",
                false,
                None,
            );
        })
        .unwrap();
        let buffer = term.backend().buffer();
        let text = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        for expected in [
            "agit name",
            "sessions to name",
            "nana/payments",
            "retry-fix",
            "s skip",
            "x ignore",
        ] {
            assert!(
                text.contains(expected),
                "missing `{expected}` from frame: {text}"
            );
        }
        assert!(
            text.contains(&crate::ui::ago(rows[0].last_active)),
            "the session row must expose last activity: {text}"
        );
    }

    #[test]
    fn narrow_naming_keeps_the_destination_and_editing_cursor_visible() {
        use ratatui::backend::TestBackend;
        let row = session("codex", "ABC", false);
        let view = vec![&row];
        let target = repo(&[]);
        let draft = format!("{}cursor-end", "branch/".repeat(20));
        for (width, height) in [(40, 10), (60, 14), (79, 24)] {
            let mut state = ListState::default();
            state.select(Some(0));
            let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
            term.draw(|frame| {
                draw(frame, &view, &mut state, Some(&target), &draft, true, None);
            })
            .unwrap();
            let buffer = term.backend().buffer();
            let text = (0..buffer.area.height)
                .map(|y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            for expected in [
                "nana/payments",
                "branch",
                "cursor-end_",
                "ABC",
                "enter adopt",
            ] {
                assert!(text.contains(expected), "missing {expected:?}: {text}");
            }
        }
    }

    #[test]
    fn narrow_naming_keeps_the_selected_identity_when_feedback_takes_a_row() {
        use ratatui::backend::TestBackend;
        let rows = [
            session("codex", "FIRST", false),
            session("codex", "MIDDLE", false),
            session("codex", "LAST", false),
        ];
        let view = rows.iter().collect::<Vec<_>>();
        let target = repo(&[]);
        for (height, notice, previous_page) in [
            (10, None, 1),
            (10, Some("choose another branch"), 1),
            (12, None, 0),
        ] {
            let mut state = ListState::default();
            state.select(Some(2));
            let mut term = Terminal::new(TestBackend::new(40, height)).unwrap();
            let mut area = Rect::default();
            term.draw(|frame| {
                area = draw(
                    frame,
                    &view,
                    &mut state,
                    Some(&target),
                    "retry-fix",
                    true,
                    notice,
                );
            })
            .unwrap();
            let buffer = term.backend().buffer();
            let text = (0..buffer.area.height)
                .map(|y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            for required in ["LAST", "nana/payments", "retry-fix_", "enter adopt"] {
                assert!(text.contains(required), "missing {required:?}: {text}");
            }
            if let Some(notice) = notice {
                assert!(text.contains(notice), "{text}");
            }
            assert_eq!(state.selected(), Some(2));
            let inner_height = area.height.saturating_sub(2) as usize;
            let heights = rows
                .iter()
                .map(|row| row_lines(row, area).len())
                .collect::<Vec<_>>();
            assert!(heights.iter().all(|height| *height <= inner_height));
            assert_eq!(
                widgets::page_selection(Some(2), &heights, inner_height, false),
                Some(previous_page)
            );
            if inner_height >= 2 {
                assert!(text.contains("/work"), "{text}");
            }
            if inner_height >= 3 {
                assert!(text.contains("fix the retry path"), "{text}");
            }
        }
    }
}
