//! `edgewasmd list` — list the functions a modules directory would serve.

use crate::cli::ListArgs;

/// Print every `*.wasm` file in `--modules-dir`, sorted.
///
/// # Errors
///
/// Returns when the directory is missing or unreadable.
pub(crate) fn run(args: &ListArgs) -> anyhow::Result<()> {
    let dir = &args.modules_dir;
    if !dir.is_dir() {
        anyhow::bail!("modules directory {} not found", dir.display());
    }

    let mut found: Vec<String> = std::fs::read_dir(dir)?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let is_wasm = entry.path().extension().is_some_and(|ext| ext == "wasm");
            is_wasm.then(|| entry.file_name().to_string_lossy().into_owned())
        })
        .collect();
    found.sort();

    if found.is_empty() {
        println!("no functions found in {}", dir.display());
        return Ok(());
    }
    for name in found {
        println!("{name}");
    }
    Ok(())
}
