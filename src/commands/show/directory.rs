use crate::adapter::{EventKind, Session};
use crate::domain::{meta, refs, repo::Repo, storage};
use crate::{Result, ui};
use std::collections::{HashMap, HashSet};

pub(super) struct Saved<'a> {
    pub repo: &'a Repo,
    pub sha: &'a str,
    pub slug: &'a str,
    pub canonical: &'a str,
}

const ROWS: usize = 16;

pub(super) fn print(session: &Session, page: usize, saved: Option<Saved<'_>>) -> Result<()> {
    let prompts: Vec<_> = session
        .events
        .iter()
        .filter(|event| event.kind == EventKind::UserPrompt)
        .collect();
    let start = (page - 1).saturating_mul(ROWS).min(prompts.len());
    let end = (start + ROWS).min(prompts.len());
    let selected = &prompts[start..end];
    let mut labels = HashMap::new();
    if let Some(saved) = &saved
        && !selected.is_empty()
    {
        let lines: HashSet<_> = selected.iter().filter_map(|event| event.line).collect();
        let wanted: HashMap<_, _> = saved
            .canonical
            .split_inclusive('\n')
            .enumerate()
            .filter(|(line, _)| lines.contains(line))
            .map(|(line, raw)| (line, storage::canonical_event_id(raw)))
            .collect();
        labels = saved.turn_labels(&wanted)?;
    }
    println!("Turn directory ({} prompts, page {page})", prompts.len());
    for (offset, event) in selected.iter().enumerate() {
        let label = match (&saved, event.line.and_then(|line| labels.get(&line))) {
            (Some(saved), Some(turn)) => format!("{}@{}#{turn}", saved.slug, saved.sha),
            _ => format!("prompt {}", start + offset + 1),
        };
        println!(
            "  {}  {}",
            ui::printable(&label),
            ui::truncate(&ui::printable(event.text.as_deref().unwrap_or("")), 96)
        );
    }
    if end < prompts.len() {
        println!("Next directory page: --page {}", page + 1);
    }
    println!(
        "Search first with `agit search`, then read a saved turn with `agit show <ref>#n`. Use `--all` for the full conversation."
    );
    Ok(())
}

impl Saved<'_> {
    fn turn_labels(&self, wanted: &HashMap<usize, String>) -> Result<HashMap<usize, u32>> {
        let chain = refs::Chain::read(self.repo, self.sha)?;
        let mut lengths = vec![0; chain.entries.len()];
        let mut modern = Vec::new();
        let mut legacy = Vec::new();
        for (index, entry) in chain.entries.iter().enumerate() {
            let Some(snapshot) = &entry.meta else {
                continue;
            };
            if snapshot.is_file_line() {
                continue;
            }
            match snapshot.layout {
                meta::LayoutVersion::V1 => {
                    modern.push((index, format!("{}:{}", entry.sha, meta::LOG_FILE)))
                }
                meta::LayoutVersion::V0 => {
                    legacy.push((index, format!("{}:{}", entry.sha, meta::LEGACY_LOG_FILE)))
                }
            }
        }
        let mut indices = modern.iter();
        self.repo.git_cat_file_batch_check(
            modern.iter().map(|(_, path)| path.clone()).collect(),
            |_, kind, size| {
                let index = indices.next().unwrap().0;
                if kind == "blob" {
                    lengths[index] = usize::try_from(size)? / (meta::EVENT_ID_HEX_LEN + 1);
                }
                Ok(())
            },
        )?;
        for (index, _) in legacy {
            lengths[index] = self
                .repo
                .show_raw_result(&chain.entries[index].sha, meta::LEGACY_LOG_FILE)?
                .map_or(0, |log| log.lines().count());
        }
        let Some(snapshot) = chain.entries.last().and_then(|entry| entry.meta.as_ref()) else {
            return Ok(HashMap::new());
        };
        let log = match snapshot.layout {
            meta::LayoutVersion::V1 => self
                .repo
                .show_raw_result(self.sha, meta::LOG_FILE)?
                .unwrap_or_default(),
            meta::LayoutVersion::V0 => {
                let raw = self
                    .repo
                    .show_raw_result(self.sha, meta::LEGACY_LOG_FILE)?
                    .unwrap_or_default();
                let mut ids = String::new();
                for line in raw.split_inclusive('\n') {
                    let envelope = storage::parse_legacy_envelope_line(line)?;
                    ids.push_str(&storage::canonical_event_id(&storage::envelope_line(
                        &envelope,
                    )));
                    ids.push('\n');
                }
                ids
            }
        };
        let ids: HashSet<_> = wanted.values().map(String::as_str).collect();
        let mut positions: HashMap<&str, Option<usize>> = HashMap::new();
        for (index, id) in log.lines().enumerate().filter(|(_, id)| ids.contains(id)) {
            positions
                .entry(id)
                .and_modify(|pos| *pos = None)
                .or_insert(Some(index));
        }
        let mut labels = HashMap::new();
        for (turn, parts) in chain.runs() {
            for part in parts {
                let first = part.checked_sub(1).map_or(0, |parent| lengths[parent]);
                let range = first..lengths[part];
                for (line, id) in wanted {
                    if positions
                        .get(id.as_str())
                        .copied()
                        .flatten()
                        .is_some_and(|pos| range.contains(&pos))
                    {
                        labels.insert(*line, turn);
                    }
                }
            }
        }
        Ok(labels)
    }
}
