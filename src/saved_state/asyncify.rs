//! Making a program savable: m-browser applies Binaryen's Asyncify itself
//! when a core module opens in a tab.
//!
//! A command can be saved only at a save point, with its call stack copied
//! into its memory, which Asyncify's transformation makes possible (see
//! docs/15-saved-states.md). The headless runner leaves the transformation
//! to whoever builds the module. In the browser, every core module that
//! needs it is transformed when it opens, once: the result is cached under
//! the module's SHA-256 in m-browser's cache directory, where the saved
//! states made from it find it again after a restart.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

use super::snapshot;

/// The WASI functions at which a program can be saved: the ones
/// saved_state::wasi gives a save point. Asyncify instruments only the code
/// that can reach calls to these, so a program grows and slows less than
/// with every import counted.
pub const SAVE_POINT_IMPORTS: &[&str] = &[
    "path_open",
    "fd_close",
    "fd_renumber",
    "fd_read",
    "fd_write",
    "fd_pread",
    "fd_pwrite",
    "poll_oneoff",
    "clock_time_get",
    "random_get",
    "sched_yield",
];

/// The module to run, and what happened, for the program's page.
pub struct Savable {
    pub module: PathBuf,
    pub note: String,
}

/// The module to run for `path` so that it can be hibernated: `path`
/// itself if it can be saved already (transformed before) or never will
/// (`snapshot::prepare` found a problem, such as threads); otherwise its
/// Asyncify version from the cache, made with Binaryen's `wasm-opt` the
/// first time. On an error the caller runs `path` as it is.
pub fn savable(path: &Path) -> Result<Savable> {
    savable_in(path, &crate::wasm::cache_dir())
}

/// `savable`, caching in `cache`.
pub fn savable_in(path: &Path, cache: &Path) -> Result<Savable> {
    let wasm = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let layout = snapshot::prepare(&wasm)?.layout;
    if let Some(problem) = layout.problems.first() {
        return Ok(Savable { module: path.into(), note: format!("this program cannot be saved: {problem}") });
    }
    if layout.asyncify {
        return Ok(Savable { module: path.into(), note: "this program can be saved: it uses Asyncify already".into() });
    }
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("module");
    let hash: String = Sha256::digest(&wasm)[..8].iter().map(|b| format!("{b:02x}")).collect();
    let cached = cache.join(format!("{stem}-asyncify-{hash}.wasm"));
    if cached.is_file() && is_savable(&cached) {
        return Ok(Savable {
            module: cached.clone(),
            note: format!("this program can be saved: it runs as its Asyncify version, {}", cached.display()),
        });
    }
    let wasm_opt = find_wasm_opt()
        .context("this program cannot be saved: Binaryen's wasm-opt was not found (set WASM_OPT to its path)")?;
    std::fs::create_dir_all(cache).with_context(|| format!("cannot create {}", cache.display()))?;
    let tmp = cached.with_extension(format!("tmp{}", std::process::id()));
    // With the module's own features first; some modules need them all
    // enabled to be read.
    let made = run_asyncify(&wasm_opt, path, &tmp, false).or_else(|_| run_asyncify(&wasm_opt, path, &tmp, true));
    if let Err(e) = made.and_then(|()| {
        if is_savable(&tmp) {
            Ok(())
        } else {
            bail!("wasm-opt's output cannot be saved either")
        }
    }) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.context("this program cannot be saved: Binaryen's Asyncify could not transform it"));
    }
    std::fs::rename(&tmp, &cached)?;
    Ok(Savable {
        module: cached.clone(),
        note: format!(
            "m-browser transformed this program with Binaryen's Asyncify so that it can be saved; the result is \
             cached as {}",
            cached.display()
        ),
    })
}

/// Whether a module can be hibernated at its WASI calls.
fn is_savable(path: &Path) -> bool {
    std::fs::read(path)
        .ok()
        .and_then(|wasm| snapshot::prepare(&wasm).ok())
        .is_some_and(|prepared| prepared.layout.asyncify && prepared.layout.problems.is_empty())
}

fn run_asyncify(wasm_opt: &Path, input: &Path, output: &Path, all_features: bool) -> Result<()> {
    let imports: Vec<String> = SAVE_POINT_IMPORTS.iter().map(|f| format!("wasi_snapshot_preview1.{f}")).collect();
    let mut command = Command::new(wasm_opt);
    command
        .arg(input)
        .arg("--asyncify")
        .arg(format!("--pass-arg=asyncify-imports@{}", imports.join(",")))
        .arg("-O1")
        .arg("-o")
        .arg(output);
    if all_features {
        command.arg("--all-features");
    }
    let out = command.output().with_context(|| format!("cannot run {}", wasm_opt.display()))?;
    if !out.status.success() {
        bail!("wasm-opt failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Binaryen's `wasm-opt`: `WASM_OPT` if set, else the first on the `PATH`.
/// `WASM_OPT=off` leaves programs as they are.
pub fn find_wasm_opt() -> Option<PathBuf> {
    match std::env::var_os("WASM_OPT") {
        Some(value) if value == "off" => None,
        Some(value) => Some(PathBuf::from(value)),
        None => std::env::var_os("PATH")
            .and_then(|paths| std::env::split_paths(&paths).map(|dir| dir.join("wasm-opt")).find(|p| p.is_file())),
    }
}
