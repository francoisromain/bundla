use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use super::BuildOptions;

#[cfg(feature = "css")]
mod css;
#[cfg(feature = "css")]
use css::css_bundle;

#[cfg(feature = "js")]
mod js;
#[cfg(feature = "js")]
use js::js_bundle;

pub const CSS_EXTENSIONS: [&str; 1] = ["css"];

pub const JS_EXTENSIONS: [&str; 6] = ["js", "mjs", "cjs", "ts", "mts", "cts"];

// `cache` is used only by the css bundler; without either bundler the build
// options and the shared helpers below are unused too. Valid small builds.
#[cfg_attr(not(feature = "css"), allow(unused_variables))]
pub async fn asset_process(
    asset_path: &Path,
    src: &Path,
    dist: &Path,
    options: &BuildOptions,
    build_id: Option<&str>,
    cache: &mut HashMap<PathBuf, String>,
    warnings: &mut Vec<String>,
) -> Result<String, String> {
    let asset_path_relative = asset_path
        .strip_prefix(src)
        .expect("canonicalized asset path is always under src");
    let ext = asset_path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let dir = asset_path_relative
        .parent()
        .unwrap_or_else(|| Path::new(""));

    match ext.as_str() {
        #[cfg(feature = "css")]
        e if CSS_EXTENSIONS.contains(&e) => css_bundle(
            asset_path, src, dist, dir, options, build_id, cache, warnings,
        ),
        #[cfg(feature = "js")]
        e if JS_EXTENSIONS.contains(&e) => {
            js_bundle(
                asset_path,
                src,
                asset_path_relative,
                dist,
                dir,
                options,
                warnings,
            )
            .await
        }

        #[cfg(not(feature = "css"))]
        e if CSS_EXTENSIONS.contains(&e) => Err(format!(
            "css bundling requires the `css` feature: {}",
            asset_path.display()
        )),
        #[cfg(not(feature = "js"))]
        e if JS_EXTENSIONS.contains(&e) => Err(format!(
            "js bundling requires the `js` feature: {}",
            asset_path.display()
        )),
        other => Err(format!(
            "unsupported asset type: .{} ({})",
            other,
            asset_path.display()
        )),
    }
}

// Shared helpers used only by the css/js bundlers.
#[cfg_attr(not(any(feature = "css", feature = "js")), allow(dead_code))]
fn file_stem_extract(source: &Path, fallback: &str) -> String {
    source
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(fallback)
        .to_string()
}

// Output directory for a relative `dir` under `dist`, created on the fly.
#[cfg_attr(not(any(feature = "css", feature = "js")), allow(dead_code))]
fn dist_mkdir(dist: &Path, dir: &Path) -> Result<PathBuf, String> {
    let out = if dir.as_os_str().is_empty() {
        dist.to_path_buf()
    } else {
        dist.join(dir)
    };
    fs::create_dir_all(&out).map_err(|err| format!("failed to create {}: {err}", out.display()))?;

    Ok(out)
}

// `name` with an optional content hash, preserving the source directory
#[cfg_attr(not(any(feature = "css", feature = "js")), allow(dead_code))]
fn file_name_output_format(stem: &str, ext: &str, bytes: &[u8], hash: bool) -> String {
    if hash {
        format!("{stem}-{}.{ext}", hash_create(bytes))
    } else {
        format!("{stem}.{ext}")
    }
}

// Std-only FNV-1a 64-bit hash, formatted as 16 hex chars.
#[cfg_attr(not(any(feature = "css", feature = "js")), allow(dead_code))]
fn hash_create(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::super::BuildOptions;
    #[cfg(feature = "js")]
    use super::super::Minify;
    use super::*;

    #[test]
    fn hash_create_matches_fnv1a_vectors() {
        assert_eq!(hash_create(b""), "cbf29ce484222325");
        assert_eq!(hash_create(b"a"), "af63dc4c8601ec8c");
    }

    #[test]
    fn hash_create_is_stable_and_distinct() {
        assert_eq!(hash_create(b"css"), hash_create(b"css"));
        assert_ne!(hash_create(b"css"), hash_create(b"js"));
    }

    #[test]
    fn file_name_output_format_with_hash() {
        let name = file_name_output_format("main", "js", b"body", true);
        assert_eq!(name, format!("main-{}.js", hash_create(b"body")));
    }

    #[test]
    fn file_name_output_format_without_hash() {
        assert_eq!(
            file_name_output_format("main", "css", b"body", false),
            "main.css"
        );
    }

    #[test]
    fn file_stem_extract_normal() {
        assert_eq!(
            file_stem_extract(Path::new("styles/main.css"), "styles"),
            "main"
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_stem_extract_non_utf8_fallback() {
        use std::os::unix::ffi::OsStrExt;

        let path = Path::new(std::ffi::OsStr::from_bytes(&[0xff]));
        assert_eq!(file_stem_extract(path, "styles"), "styles");
    }

    #[test]
    fn dist_mkdir_root_dir_resolves_to_dist() {
        let dir = tempdir().unwrap();
        let dist = dir.path().join("out");

        let out = dist_mkdir(&dist, Path::new("")).unwrap();
        assert_eq!(out, dist);
        assert!(dist.is_dir());
    }

    #[test]
    fn dist_mkdir_nested_dir_creates_subtree() {
        let dir = tempdir().unwrap();
        let dist = dir.path().join("out");

        let out = dist_mkdir(&dist, Path::new("a/b")).unwrap();
        assert_eq!(out, dist.join("a/b"));
        assert!(dist.join("a/b").is_dir());
    }

    #[cfg(feature = "css")]
    #[tokio::test]
    async fn asset_process_extension_is_case_insensitive() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        let dist = src.join("out");
        fs::write(src.join("THEME.CSS"), "body { color: red; }").unwrap();

        let name = asset_process(
            &src.join("THEME.CSS"),
            &src,
            &dist,
            &BuildOptions::DEV,
            None,
            &mut HashMap::new(),
            &mut vec![],
        )
        .await
        .unwrap();
        assert_eq!(name, "THEME.css");
        assert!(dist.join("THEME.css").is_file());
        assert!(dist.join("THEME.css.map").is_file());
    }

    #[cfg(feature = "css")]
    #[tokio::test]
    async fn asset_process_dispatch_css() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        let dist = src.join("out");
        let styles = src.join("styles");
        fs::create_dir_all(&styles).unwrap();
        fs::write(styles.join("theme.css"), "body { color: red; }").unwrap();

        let name = asset_process(
            &styles.join("theme.css"),
            &src,
            &dist,
            &BuildOptions::DEV,
            None,
            &mut HashMap::new(),
            &mut vec![],
        )
        .await
        .unwrap();
        assert_eq!(name, "theme.css");
        assert!(dist.join("styles/theme.css").is_file());
        assert!(dist.join("styles/theme.css.map").is_file());
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn asset_process_dispatch_js() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        let dist = src.join("out");
        let scripts = src.join("scripts");
        fs::create_dir_all(&scripts).unwrap();
        fs::write(scripts.join("app.js"), "console.log('hi');\n").unwrap();

        let name = asset_process(
            &scripts.join("app.js"),
            &src,
            &dist,
            &BuildOptions::DEV,
            None,
            &mut HashMap::new(),
            &mut vec![],
        )
        .await
        .unwrap();
        assert_eq!(name, "app.js");
        assert!(dist.join("scripts/app.js").is_file());
        assert!(dist.join("scripts/app.js.map").is_file());
    }

    #[tokio::test]
    async fn asset_process_unsupported_extension() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        let dist = src.join("out");
        fs::write(src.join("image.png"), "png").unwrap();

        let err = asset_process(
            &src.join("image.png"),
            &src,
            &dist,
            &BuildOptions::DEV,
            None,
            &mut HashMap::new(),
            &mut vec![],
        )
        .await
        .unwrap_err();
        assert!(err.contains("unsupported asset type"), "got: {err}");
    }

    #[cfg(feature = "js")]
    #[tokio::test]
    async fn js_hash_sourcemap_pair_maps_entry_and_map() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        let dist = src.join("out");
        let scripts = src.join("scripts");
        fs::create_dir_all(&scripts).unwrap();
        fs::write(scripts.join("app.js"), "console.log('hi');\n").unwrap();

        let options = BuildOptions {
            minify: Minify::ALL,
            sourcemap: true,
            hash: true,
            base: None,
        };
        let name = asset_process(
            &scripts.join("app.js"),
            &src,
            &dist,
            &options,
            None,
            &mut HashMap::new(),
            &mut vec![],
        )
        .await
        .unwrap();

        let dist_dir = dist.join("scripts");
        assert!(name.starts_with("app-") && name.ends_with(".js"), "{name}");
        assert!(dist_dir.join(&name).is_file(), "missing {}", name);
        let map_name = format!("{name}.map");
        assert!(
            dist_dir.join(&map_name).is_file(),
            "missing paired sourcemap {}",
            map_name
        );
        let code = fs::read_to_string(dist_dir.join(&name)).unwrap();
        assert!(
            code.trim_end()
                .ends_with(&format!("//# sourceMappingURL={map_name}")),
            "entry must end with a patched sourceMappingURL comment, got: {code:?}"
        );
        let names: Vec<String> = fs::read_dir(&dist_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !names.contains(&"app.js".to_string()),
            "unhashed entry must not remain: {names:?}"
        );
        assert!(
            !names.contains(&"app.js.map".to_string()),
            "unpaired map must not remain: {names:?}"
        );
    }
}
