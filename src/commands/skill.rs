use crate::{ExitCode, Result};
use clap::{Args as ClapArgs, Subcommand};
use std::path::PathBuf;

#[derive(ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub action: Action,
}

#[derive(Subcommand)]
pub enum Action {
    /// Package the AgentGit Skill for a client that imports ZIP archives manually
    Archive(ArchiveArgs),
}

#[derive(ClapArgs)]
pub struct ArchiveArgs {
    /// Write the ZIP archive to this path. The destination must not already exist.
    #[arg(value_name = "ZIP")]
    pub path: PathBuf,
}

pub fn archive(args: Args) -> Result<ExitCode> {
    let Action::Archive(args) = args.action;
    export(&args.path)
}

fn export(path: &std::path::Path) -> Result<ExitCode> {
    use anyhow::Context as _;
    let parent = path.parent().filter(|dir| !dir.as_os_str().is_empty());
    let staging = tempfile::tempdir_in(parent.unwrap_or_else(|| std::path::Path::new(".")))?;
    let bundle = staging.path().join("agit");
    if !crate::commands::setup::write_skill_bundle(&bundle) {
        anyhow::bail!("could not prepare the AgentGit Skill bundle");
    }
    let archive = staging.path().join("agit.zip");
    let file = std::fs::File::create(&archive)?;
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, source) in std::iter::once(("agit/SKILL.md".to_owned(), bundle.join("SKILL.md")))
        .chain(std::iter::once((
            "agit/VERSION".to_owned(),
            bundle.join("VERSION"),
        )))
        .chain(
            crate::commands::skill_bundle::SUBSKILLS
                .iter()
                .map(|(name, _)| {
                    (
                        format!("agit/references/commands/{name}.md"),
                        bundle
                            .join(crate::commands::skill_bundle::REFERENCES_DIR)
                            .join(format!("{name}.md")),
                    )
                }),
        )
    {
        zip.start_file(name, options)?;
        let mut input = std::fs::File::open(source)?;
        std::io::copy(&mut input, &mut zip)?;
    }
    zip.finish()?.sync_all()?;
    tempfile::TempPath::try_from_path(archive)?
        .persist_noclobber(path)
        .map_err(|error| error.error)
        .with_context(|| format!("could not write Skill archive to {}", path.display()))?;
    Ok(ExitCode::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[test]
    fn archive_cli_packages_complete_skill_and_never_replaces_a_file() {
        let directory = tempfile::tempdir().unwrap();
        let archive_path = directory.path().join("agit-skill.zip");
        let parsed = crate::commands::Cli::try_parse_from([
            "agit",
            "skill",
            "archive",
            archive_path.to_str().unwrap(),
        ])
        .unwrap();
        let Some(crate::commands::Commands::Skill(args)) = parsed.command else {
            panic!("skill archive should parse as the skill command");
        };
        assert_eq!(archive(args).unwrap(), ExitCode::Ok);
        let mut archive =
            zip::ZipArchive::new(std::fs::File::open(&archive_path).unwrap()).unwrap();
        assert!(archive.by_name("agit/SKILL.md").is_ok());
        assert!(archive.by_name("agit/VERSION").is_ok());
        assert!(archive.by_name("agit/references/commands/setup.md").is_ok());

        std::fs::write(&archive_path, b"keep this file").unwrap();
        assert!(export(&archive_path).is_err());
        assert_eq!(std::fs::read(&archive_path).unwrap(), b"keep this file");
    }
}
