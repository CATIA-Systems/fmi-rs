//! Layout of an extracted Functional Mock-up Unit (FMU) archive.

use std::path::Path;

/// Lists platform identifiers present in an extracted FMU directory.
///
/// Binary platforms are the immediate subdirectories of `binaries/` (for example
/// `x86_64-linux` or `win64`). Binary platform names are sorted lexicographically
///  after that entry.
///
/// Returns an empty vector when `binaries/` is not present.
pub fn list_supported_platforms(extracted: impl AsRef<Path>) -> std::io::Result<Vec<String>> {
    let mut platforms = Vec::new();

    let binaries_path = extracted.as_ref().join("binaries");
    if binaries_path.is_dir() {
        let mut binary_platforms = Vec::new();
        for entry in std::fs::read_dir(binaries_path)? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && let Some(name) = entry.file_name().to_str()
            {
                binary_platforms.push(name.to_owned());
            }
        }
        binary_platforms.sort();
        platforms.extend(binary_platforms);
    }

    Ok(platforms)
}
