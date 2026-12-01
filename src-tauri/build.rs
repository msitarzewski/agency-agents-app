use std::path::{Path, PathBuf};
use std::{env, fs, io};

fn main() {
    tauri_build::build();
    copy_baseline_corpus_to_profile_dir();
}

/// `tauri_build::build()` copies `bundle.resources` next to the dev binary by
/// walking three levels up from `OUT_DIR`. Newer Cargo nests `OUT_DIR` one
/// level deeper (`target/<profile>/build/<pkg>/<hash>/out`), so that copy lands
/// in `target/<profile>/build/` and the dev app can't find its baseline corpus
/// at `<exe dir>/resources/corpus-baseline` (see `corpus::resolve_active`).
///
/// Resolve the profile dir as the parent of the `build` component instead,
/// which is correct for both layouts, and copy the corpus there. Bundled
/// release installers are unaffected: the bundler copies resources itself.
fn copy_baseline_corpus_to_profile_dir() {
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is set by cargo"));
    let Some(profile_dir) = out_dir
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "build"))
        .and_then(Path::parent)
    else {
        println!(
            "cargo:warning=could not locate target profile dir from OUT_DIR; skipping corpus copy"
        );
        return;
    };

    let src = Path::new("resources").join("corpus-baseline");
    let dst = profile_dir.join("resources").join("corpus-baseline");
    if let Err(e) = copy_dir(&src, &dst) {
        println!(
            "cargo:warning=failed to copy baseline corpus to {}: {e}",
            dst.display()
        );
    }
}

fn copy_dir(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}
