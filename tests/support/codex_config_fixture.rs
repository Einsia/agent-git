//! Configuration-only Codex responses keep installation tests independent of host runtimes.
#![allow(dead_code)]

use std::ffi::OsString;
use std::sync::OnceLock;

pub fn path() -> OsString {
    static DIRECTORY: OnceLock<tempfile::TempDir> = OnceLock::new();
    let directory = DIRECTORY.get_or_init(|| {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory
            .path()
            .join(if cfg!(windows) { "codex.exe" } else { "codex" });
        let output =
            std::process::Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
                .arg(
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("tests/support/codex_config_runtime.rs"),
                )
                .arg("--edition=2024")
                .arg("-o")
                .arg(&executable)
                .output()
                .unwrap();
        assert!(
            output.status.success(),
            "fixture compiler: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        directory
    });
    std::env::join_paths(std::iter::once(directory.path().to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap()
}

pub const SHELL_CONFIG: &str = r#"if [ "${1-}" = app-server ]; then
    while IFS= read -r request; do
        case "$request" in
            *'"method":"initialize"'*) printf '%s\n' '{"id":1,"result":{}}' ;;
            *'"method":"config/read"'*) printf '%s\n' '{"id":2,"result":{"config":{"model_provider":null,"model_providers":{}}}}' ;;
            *'"method":"thread/read"'*) printf '%s\n' '{"id":3,"error":{"code":-32600,"message":"fixture has no indexed thread"}}' ;;
        esac
    done
    exit 0
fi
"#;
