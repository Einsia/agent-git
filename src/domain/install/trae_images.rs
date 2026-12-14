//! Explicit online registration followed by stopped-store installation.

use crate::adapter::{self, Installed, UserContent};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Serialize, Deserialize)]
struct Journal {
    version: u32,
    source: String,
    product: String,
    cwd: String,
    session_id: String,
    account: Option<String>,
    build: Option<String>,
    state: String,
    in_flight: Option<String>,
    resources: BTreeMap<String, String>,
}
fn private_dir(path: &Path) -> Result<()> {
    if !path.exists() {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(path)?;
    }
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir() && !meta.file_type().is_symlink(),
        "unsafe registration journal directory"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "registration journal directory must be private"
        );
    }
    Ok(())
}
fn save(path: &Path, journal: &Journal) -> Result<()> {
    let root = path.parent().context("journal parent unavailable")?;
    let mut temp = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(&mut temp, journal)?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    File::open(root)?.sync_all()?;
    Ok(())
}
fn read(path: &Path) -> Result<Journal> {
    let (mut file, meta) = adapter::native_snapshot::open_unchanged(path, |n| {
        if n <= 1024 * 1024 {
            Ok(())
        } else {
            Err(adapter::native_snapshot::Unavailable::BudgetExceeded)
        }
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "registration journal must be private"
        );
    }
    let mut bytes = Vec::new();
    use std::io::Read;
    (&mut file).take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 1024 * 1024,
        "registration journal exceeds budget"
    );
    adapter::native_snapshot::finish_unchanged(&file, path, &meta, bytes.len())?;
    Ok(serde_json::from_slice(&bytes)?)
}
fn validate(j: &Journal, source: &str, product: &str, cwd: &Path) -> Result<()> {
    ensure!(
        j.version == 1
            && j.source == source
            && j.product == product
            && j.cwd == cwd.to_string_lossy(),
        "registration journal binding differs"
    );
    ensure!(
        matches!(
            j.state.as_str(),
            "prepared" | "registering" | "registered" | "installing" | "installed"
        ),
        "unknown registration state"
    );
    ensure!(
        j.in_flight.is_none(),
        "a prior image upload has an unknown outcome; inspect the registration journal before retrying"
    );
    ensure!(
        !matches!(j.state.as_str(), "installing" | "installed"),
        "a prior native installation may already exist; inspect its session ID before retrying"
    );
    Ok(())
}

pub(super) fn install_saved(
    envelopes: &str,
    product: &str,
    cwd: &Path,
) -> Result<(Installed, bool)> {
    ensure!(
        cfg!(target_os = "macos"),
        "automatic Trae image registration requires macOS"
    );
    ensure!(
        matches!(product, "trae" | "trae-cn"),
        "--register-images requires --as trae or trae-cn"
    );
    let cwd = fs::canonicalize(cwd).context("destination project unavailable")?;
    let (session, details) = crate::domain::transcript::display::parse_with_details(envelopes)?;
    details.validate_images()?;
    let mut images = BTreeMap::new();
    for index in 0..session.events.len() {
        for block in details.images(index) {
            if let UserContent::Image(image) = block {
                let digest = adapter::trae::validate_user_image(image)?;
                images.entry(digest).or_insert_with(|| image.data.clone());
            }
        }
    }
    ensure!(
        !images.is_empty(),
        "--register-images found no supported user PNG images"
    );
    ensure!(
        images.len() <= 32 && images.values().map(String::len).sum::<usize>() <= 64 * 1024 * 1024,
        "image registration batch exceeds budget"
    );
    let source = hex::encode(Sha256::digest(envelopes.as_bytes()));
    let mut key = Sha256::new();
    key.update(source.as_bytes());
    key.update([0]);
    key.update(product.as_bytes());
    key.update([0]);
    key.update(cwd.to_string_lossy().as_bytes());
    let name = hex::encode(key.finalize());
    let root = crate::infra::config::agit_home()?.join("trae-image-registrations");
    private_dir(&root)?;
    let lock_path = root.join(format!("{name}.lock"));
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let lock = options.open(&lock_path)?;
    ensure!(lock.metadata()?.is_file(), "invalid registration lock");
    fs2::FileExt::try_lock_exclusive(&lock).context("this image restore is already running")?;
    let path = root.join(format!("{name}.json"));
    let journal = if path.exists() {
        read(&path)?
    } else {
        Journal {
            version: 1,
            source: source.clone(),
            product: product.into(),
            cwd: cwd.to_string_lossy().into(),
            session_id: adapter::get(product)?.mint_id(),
            account: None,
            build: None,
            state: "prepared".into(),
            in_flight: None,
            resources: BTreeMap::new(),
        }
    };
    validate(&journal, &source, product, &cwd)?;
    // Conversion must succeed before a native upload can create external resources.
    let placeholders = images
        .keys()
        .map(|digest| {
            (
                digest.clone(),
                format!("agit-preflight/i18n/account/image/{digest}_png_64x64"),
            )
        })
        .collect();
    let preflight = adapter::trae::render_registered_images(
        &session,
        &journal.session_id,
        &cwd,
        product,
        &details,
        &placeholders,
    )?;
    adapter::trae::check_registered_image_rows(product, &preflight, &cwd)?;
    save(&path, &journal)?;
    let mut request = tempfile::NamedTempFile::new_in(&root)?;
    serde_json::to_writer(
        &mut request,
        &serde_json::json!({"source":source,"product":product,"cwd":cwd,"images":images.iter().map(|(sha256,data)|serde_json::json!({"sha256":sha256,"data":data})).collect::<Vec<_>>()}),
    )?;
    request.flush()?;
    request.as_file().sync_all()?;
    let mut script = tempfile::Builder::new().suffix(".mjs").tempfile_in(&root)?;
    script.write_all(include_bytes!("trae_images/native_bridge.mjs"))?;
    script.flush()?;
    crate::ui::warning(
        "Registering history images online through Trae's current account. A temporary loopback bridge opens a dedicated window and closes it before installation.",
    );
    crate::ui::hint(&format!("private registration journal: {}", path.display()));
    let mut child = Command::new("node")
        .arg(script.path())
        .arg(request.path())
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .context("automatic registration requires Node.js 22 or newer on PATH")?;
    let deadline = Instant::now() + Duration::from_secs(120 + 95 * images.len() as u64);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            #[cfg(unix)]
            unsafe {
                libc::kill(child.id() as i32, libc::SIGTERM);
            }
            let grace = Instant::now() + Duration::from_secs(25);
            while Instant::now() < grace {
                if child.try_wait()?.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if child.try_wait()?.is_none() {
                child.kill()?;
                child.wait()?;
            }
            anyhow::bail!(
                "native registration timed out; inspect {} and close any remaining target window before retrying",
                path.display()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    ensure!(
        status.success(),
        "image registration failed; resources may already be registered; inspect {} before retrying",
        path.display()
    );
    let mut journal = read(&path)?;
    validate(&journal, &source, product, &cwd)?;
    ensure!(
        journal.state == "registered"
            && journal.account.as_ref().is_some_and(|s| s.len() == 64)
            && journal.resources.len() == images.len()
            && images.keys().all(|key| journal.resources.contains_key(key)),
        "incomplete image registration result"
    );
    let raw = adapter::trae::render_registered_images(
        &session,
        &journal.session_id,
        &cwd,
        product,
        &details,
        &journal.resources,
    )?;
    journal.state = "installing".into();
    save(&path, &journal)?;
    let installed=adapter::trae::install_registered_images(&raw,&journal.session_id,&cwd,product).with_context(||format!("native installation may be incomplete; inspect session {} and journal {} before retrying",journal.session_id,path.display()))?;
    journal.state = "installed".into();
    save(&path, &journal)?;
    Ok((installed, true))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    fn journal() -> Journal {
        Journal {
            version: 1,
            source: "source".into(),
            product: "trae".into(),
            cwd: "/project".into(),
            session_id: "0123456789abcdef01234567".into(),
            account: None,
            build: None,
            state: "prepared".into(),
            in_flight: None,
            resources: BTreeMap::new(),
        }
    }
    #[test]
    fn uncertain_upload_or_install_never_becomes_a_blind_retry() {
        let mut j = journal();
        let cwd = Path::new("/project");
        assert!(validate(&j, "source", "trae", cwd).is_ok());
        assert!(validate(&j, "source", "trae-cn", cwd).is_err());
        assert!(validate(&j, "changed", "trae", cwd).is_err());
        assert!(validate(&j, "source", "trae", Path::new("/other")).is_err());
        j.in_flight = Some("digest".into());
        assert!(validate(&j, "source", "trae", cwd).is_err());
        j.in_flight = None;
        for state in ["installing", "installed"] {
            j.state = state.into();
            assert!(validate(&j, "source", "trae", cwd).is_err());
        }
    }
    #[test]
    fn private_journal_roundtrip_retains_success_before_next_operation() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("journal.json");
        let mut j = journal();
        j.resources.insert(
            "image-digest".into(),
            "bucket/i18n/user/image/image_png_64x64".into(),
        );
        save(&path, &j).unwrap();
        let saved = read(&path).unwrap();
        assert_eq!(saved.resources, j.resources);
        j.in_flight = Some("next-image".into());
        save(&path, &j).unwrap();
        assert!(read(&path).unwrap().in_flight.is_some());
    }
}
