use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use lightningcss::rules::CssRule;
use lightningcss::stylesheet::{MinifyOptions, ParserOptions, PrinterOptions, StyleSheet};
use parcel_sourcemap::SourceMap;

use super::{
    super::{BuildOptions, Minify, path},
    dist_mkdir, file_name_output_format, file_stem_extract,
};

// Threaded through the recursive bundling; grouping them keeps the
// signatures readable.
struct CssState<'a> {
    cache: &'a mut HashMap<PathBuf, String>,
    warnings: &'a mut Vec<String>,
    build_id: Option<&'a str>,
}

pub fn css_bundle(
    asset_path: &Path,
    src: &Path,
    dist: &Path,
    dir: &Path,
    options: &BuildOptions,
    build_id: Option<&str>,
    cache: &mut HashMap<PathBuf, String>,
    warnings: &mut Vec<String>,
) -> Result<String, String> {
    let mut stack: Vec<PathBuf> = Vec::new();
    let mut state = CssState {
        cache,
        warnings,
        build_id,
    };
    css_bundle_rec(asset_path, src, dist, dir, options, &mut state, &mut stack)
}

// The stack carries the in-progress sources so that a cycle in the `@import`
// graph is detected instead of recursing forever
fn css_bundle_rec(
    asset_path: &Path,
    src: &Path,
    dist: &Path,
    dir: &Path,
    options: &BuildOptions,
    state: &mut CssState,
    stack: &mut Vec<PathBuf>,
) -> Result<String, String> {
    let asset_path =
        fs::canonicalize(asset_path).map_err(|err| format!("css source unreadable: {err}"))?;
    let css_code =
        fs::read_to_string(&asset_path).map_err(|err| format!("css source unreadable: {err}"))?;
    let mut stylesheet = StyleSheet::parse(&css_code, ParserOptions::default())
        .map_err(|err| format!("css parse error: {err}"))?;

    stack.push(asset_path.clone());
    let err = css_imports_rewrite(
        &mut stylesheet,
        &asset_path,
        src,
        dist,
        options,
        state,
        stack,
    );
    stack.pop();
    err?;

    if options.minify.contains(Minify::CSS) {
        stylesheet
            .minify(MinifyOptions::default())
            .map_err(|err| format!("css minify error: {err}"))?;
    }

    let file_stem = file_stem_extract(&asset_path, "styles");

    let mut map = SourceMap::new("/");
    let result = stylesheet
        .to_css(PrinterOptions {
            minify: options.minify.contains(Minify::CSS),
            source_map: options.sourcemap.then_some(&mut map),
            ..PrinterOptions::default()
        })
        .map_err(|err| format!("css print error: {err}"))?;

    let mut code = result.code;

    let name = file_name_output_format(&file_stem, "css", code.as_bytes(), options.hash);
    let out = dist_mkdir(dist, dir)?;
    if options.sourcemap {
        let map_json = map
            .to_json(None)
            .map_err(|err| format!("css sourcemap serialization error: {err}"))?;
        // The map shares the output name (`theme.css.map`, or `theme-<hash>.css.map`)
        let map_name = format!("{name}.map");
        fs::write(out.join(&map_name), map_json)
            .map_err(|err| format!("css sourcemap write error: {err}"))?;
        code.push_str(&format!("\n/*# sourceMappingURL={map_name} */"));
    }

    fs::write(out.join(&name), code).map_err(|err| format!("css output write error: {err}"))?;
    Ok(name)
}

// - bundle every relative `@import` target and rewrite url to its output name
// - root-relative targets are bundled when they start with the base,
//   and left untouched otherwise
// - remotes are left untouched
// - missing local targets are hard errors
// - @import targets inherit `options.hash`: prod hashes them, dev keeps stable
//   names and adds a per-build `b=` query so imports refetch after reload.
fn css_imports_rewrite(
    stylesheet: &mut StyleSheet,
    asset_path: &Path,
    src: &Path,
    dist: &Path,
    options: &BuildOptions,
    state: &mut CssState,
    stack: &mut Vec<PathBuf>,
) -> Result<(), String> {
    for import in stylesheet.rules.0.iter_mut().filter_map(|rule| match rule {
        CssRule::Import(import) => Some(import),
        _ => None,
    }) {
        let import_ref = import.url.as_ref();
        let (import_ref_cleaned, _) = path::url_ref_split(import_ref);
        let Some(import_path) =
            path::asset_ref_path_resolve(src, asset_path, import_ref, options.base.as_deref())?
        else {
            if options.base.is_none() && path::is_root_relative(import_ref_cleaned.trim()) {
                state
                    .warnings
                    .push(path::asset_ref_skip_warn(import_ref, asset_path));
            }
            continue;
        };
        if stack.contains(&import_path) {
            return Err(format!(
                "css import cycle: '{}' imports {}",
                asset_path.display(),
                import_path.display()
            ));
        }

        let file_name = match state.cache.get(&import_path).cloned() {
            Some(file_name) => file_name,
            None => {
                let imported_dir = import_path
                    .strip_prefix(src)
                    .map_err(|_| {
                        format!(
                            "css import escapes source: {} (imported from {})",
                            import_path.display(),
                            asset_path.display()
                        )
                    })?
                    .parent()
                    .unwrap_or_else(|| Path::new(""))
                    .to_path_buf();
                let file_name = css_bundle_rec(
                    &import_path,
                    src,
                    dist,
                    &imported_dir,
                    options,
                    state,
                    stack,
                )?;
                state.cache.insert(import_path.clone(), file_name.clone());
                file_name
            }
        };

        // Pass the original ref so existing ?query/#fragment are preserved.
        let mut rewritten = path::asset_ref_rewrite(import_ref, &file_name);
        if let Some(id) = state.build_id {
            rewritten = path::url_query_param_add(&rewritten, "b", id);
        }
        import.url = rewritten.into();
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    fn write_css(source: &Path, content: &str) {
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(source, content).unwrap();
    }

    fn bundle_css(
        source: &Path,
        src: &Path,
        dist: &Path,
        dir: &Path,
        options: &BuildOptions,
    ) -> Result<String, String> {
        let build_id = (!options.hash).then_some("testbuild");
        css_bundle(
            source,
            src,
            dist,
            dir,
            options,
            build_id,
            &mut HashMap::new(),
            &mut Vec::new(),
        )
    }

    fn list_names(dir: &Path) -> Vec<String> {
        if !dir.exists() {
            return Vec::new();
        }
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn css_parse_error_on_invalid_rules() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        let source = src.join("styles/bad.css");
        write_css(&source, "}");

        let err = bundle_css(
            &source,
            &src,
            &src.join("out"),
            Path::new("styles"),
            &BuildOptions::DEV,
        )
        .unwrap_err();
        assert!(err.contains("css parse error"), "got: {err}");
    }

    #[test]
    fn css_source_unreadable_errs() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        let source = src.join("missing.css");

        let err = bundle_css(
            &source,
            &src,
            &src.join("out"),
            Path::new(""),
            &BuildOptions::DEV,
        )
        .unwrap_err();
        assert!(err.contains("css source unreadable"), "got: {err}");
    }

    #[test]
    fn css_dev_emits_map_and_sourcemap_tail() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        let source = src.join("styles/theme.css");
        write_css(&source, "body { color: red; }\n");
        let dist = src.join("out");

        let name = bundle_css(
            &source,
            &src,
            &dist,
            Path::new("styles"),
            &BuildOptions::DEV,
        )
        .unwrap();
        assert_eq!(name, "theme.css");
        let code = fs::read_to_string(dist.join("styles/theme.css")).unwrap();
        assert!(
            code.ends_with("/*# sourceMappingURL=theme.css.map */"),
            "got: {code}"
        );
        assert!(dist.join("styles/theme.css.map").is_file());
    }

    #[test]
    fn css_hash_sourcemap_pair_maps_output() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        let source = src.join("styles/theme.css");
        write_css(&source, "body { color: red; }\n");
        let dist = src.join("out");
        let options = BuildOptions {
            minify: Minify::ALL,
            sourcemap: true,
            hash: true,
            base: None,
        };

        let name = bundle_css(&source, &src, &dist, Path::new("styles"), &options).unwrap();
        assert!(
            name.starts_with("theme-") && name.ends_with(".css"),
            "got: {name}"
        );
        let map_name = format!("{name}.map");
        assert!(
            dist.join("styles").join(&map_name).is_file(),
            "missing paired sourcemap {map_name}"
        );
        let code = fs::read_to_string(dist.join("styles").join(&name)).unwrap();
        assert!(
            code.ends_with(&format!("/*# sourceMappingURL={map_name} */")),
            "css must end with a patched sourceMappingURL comment, got: {code:?}"
        );
        assert!(
            !dist.join("styles/theme.map").exists(),
            "unpaired theme.map must not remain"
        );
    }

    #[test]
    fn css_prod_minifies_and_hashes_without_map() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        let source = src.join("styles/theme.css");
        write_css(&source, "body { color: red; }\n");
        let dist = src.join("out");

        let name = bundle_css(
            &source,
            &src,
            &dist,
            Path::new("styles"),
            &BuildOptions::PROD,
        )
        .unwrap();
        assert!(
            name.starts_with("theme-") && name.ends_with(".css"),
            "got: {name}"
        );
        assert!(!dist.join("styles/theme.map").exists());
        let code = fs::read_to_string(dist.join("styles").join(&name)).unwrap();
        assert!(code.contains("color"), "got: {code}");
        assert!(
            !code.contains(char::is_whitespace),
            "expected minified output, got: {code}"
        );
    }

    #[test]
    fn css_import_rewritten_in_prod() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(src.join("styles/sub")).unwrap();
        write_css(
            &src.join("styles/main.css"),
            "@import url(\"https://cdn.example.com/remote.css\");\n@import url(\"./sub/reset.css\");\nbody { color: red; }\n",
        );
        write_css(&src.join("styles/sub/reset.css"), "p { margin: 0; }\n");
        let dist = src.join("out");

        bundle_css(
            &src.join("styles/main.css"),
            &src,
            &dist,
            Path::new("styles"),
            &BuildOptions::PROD,
        )
        .unwrap();

        let resets = list_names(&dist.join("styles/sub"));
        assert_eq!(resets.len(), 1, "expected one reset output: {resets:?}");
        let reset_name = &resets[0];
        assert!(
            reset_name.starts_with("reset-") && reset_name.ends_with(".css"),
            "{reset_name}"
        );
        assert!(
            dist.join("styles/sub").join(reset_name).is_file(),
            "missing {}",
            dist.join("styles/sub").join(reset_name).display()
        );

        let mains = list_names(&dist.join("styles"));
        assert_eq!(mains.len(), 1, "expected one main output: {mains:?}");
        let out_code = fs::read_to_string(dist.join("styles").join(&mains[0])).unwrap();
        assert!(out_code.contains(reset_name), "got: {out_code}");
        assert!(
            out_code.contains("cdn.example.com/remote.css"),
            "remote import must be left as-is, got: {out_code}"
        );
    }

    #[test]
    fn css_import_preserves_media_query() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(src.join("styles/sub")).unwrap();
        write_css(
            &src.join("styles/main.css"),
            "@import url(\"./sub/reset.css\") (min-width: 100px);\nbody { color: red; }\n",
        );
        write_css(&src.join("styles/sub/reset.css"), "p { margin: 0; }\n");
        let dist = src.join("out");

        bundle_css(
            &src.join("styles/main.css"),
            &src,
            &dist,
            Path::new("styles"),
            &BuildOptions::DEV,
        )
        .unwrap();

        let resets: Vec<String> = list_names(&dist.join("styles/sub"))
            .into_iter()
            .filter(|n| n.ends_with(".css"))
            .collect();
        assert_eq!(
            resets,
            ["reset.css"],
            "dev import target must keep its source name"
        );
        let out_code = fs::read_to_string(dist.join("styles/main.css")).unwrap();
        assert!(
            out_code.contains("./sub/reset.css?b=testbuild"),
            "dev import must be cache-busted: {out_code}"
        );
        assert!(
            out_code.contains("width") && out_code.contains("100px"),
            "media condition kept, got: {out_code}"
        );
        let reset_code = fs::read_to_string(dist.join("styles/sub/reset.css")).unwrap();
        assert!(reset_code.contains("margin"), "got: {reset_code}");
    }

    #[test]
    fn css_import_dev_keeps_stable_names() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(src.join("styles/sub")).unwrap();
        let main_source = src.join("styles/main.css");
        let reset_source = src.join("styles/sub/reset.css");
        write_css(&main_source, "@import url(\"./sub/reset.css\");\nbody{}\n");
        let first_dist = src.join("out1");

        write_css(&reset_source, "p { margin: 0; }\n");
        bundle_css(
            &main_source,
            &src,
            &first_dist,
            Path::new("styles"),
            &BuildOptions::DEV,
        )
        .unwrap();
        let first_resets: Vec<String> = list_names(&first_dist.join("styles/sub"))
            .into_iter()
            .filter(|n| n.ends_with(".css"))
            .collect();
        assert_eq!(
            first_resets,
            ["reset.css"],
            "dev import target must keep its source name"
        );
        let first_main = fs::read_to_string(first_dist.join("styles/main.css")).unwrap();
        assert!(
            first_main.contains("./sub/reset.css?b=testbuild"),
            "dev import must be cache-busted: {first_main}"
        );
        assert!(!first_main.contains("reset-"), "got: {first_main}");

        let second_dist = src.join("out2");
        write_css(&reset_source, "p { margin: 0 0 1rem; }\n");
        bundle_css(
            &main_source,
            &src,
            &second_dist,
            Path::new("styles"),
            &BuildOptions::DEV,
        )
        .unwrap();
        let second_resets: Vec<String> = list_names(&second_dist.join("styles/sub"))
            .into_iter()
            .filter(|n| n.ends_with(".css"))
            .collect();
        assert_eq!(
            second_resets,
            ["reset.css"],
            "the dev output name must not change between builds"
        );
        let reset_code = fs::read_to_string(second_dist.join("styles/sub/reset.css")).unwrap();
        assert!(reset_code.contains("1rem"), "got: {reset_code}");
        let second_main = fs::read_to_string(second_dist.join("styles/main.css")).unwrap();
        assert!(
            second_main.contains("./sub/reset.css?b=testbuild"),
            "dev import must stay cache-busted: {second_main}"
        );
    }

    #[test]
    fn css_import_dev_preserves_query_and_adds_build_id() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(src.join("styles/sub")).unwrap();
        write_css(
            &src.join("styles/main.css"),
            "@import url(\"./sub/reset.css?foo=1\");\nbody{}\n",
        );
        write_css(&src.join("styles/sub/reset.css"), "p { margin: 0; }\n");
        let dist = src.join("out");

        bundle_css(
            &src.join("styles/main.css"),
            &src,
            &dist,
            Path::new("styles"),
            &BuildOptions::DEV,
        )
        .unwrap();

        let out_code = fs::read_to_string(dist.join("styles/main.css")).unwrap();
        assert!(
            out_code.contains("./sub/reset.css?foo=1&b=testbuild"),
            "existing query must be preserved and build id appended: {out_code}"
        );
    }

    #[test]
    fn css_import_dev_busts_nested_imports() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(src.join("styles/sub")).unwrap();
        write_css(
            &src.join("styles/main.css"),
            "@import url(\"./sub/mid.css\");\nbody{}\n",
        );
        write_css(
            &src.join("styles/sub/mid.css"),
            "@import url(\"./leaf.css\");\np{color:red}\n",
        );
        write_css(&src.join("styles/sub/leaf.css"), "a{color:blue}\n");
        let dist = src.join("out");

        bundle_css(
            &src.join("styles/main.css"),
            &src,
            &dist,
            Path::new("styles"),
            &BuildOptions::DEV,
        )
        .unwrap();

        let main = fs::read_to_string(dist.join("styles/main.css")).unwrap();
        assert!(main.contains("./sub/mid.css?b=testbuild"), "got: {main}");
        let mid = fs::read_to_string(dist.join("styles/sub/mid.css")).unwrap();
        assert!(mid.contains("./leaf.css?b=testbuild"), "got: {mid}");
    }

    #[test]
    fn css_import_dedup_across_parents() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(src.join("styles/shared")).unwrap();
        write_css(
            &src.join("styles/main.css"),
            "@import url(\"./shared/reset.css\");\nbody{}\n",
        );
        write_css(
            &src.join("styles/theme.css"),
            "@import url(\"./shared/reset.css\");\np{}\n",
        );
        write_css(&src.join("styles/shared/reset.css"), "a{}\n");
        let dist = src.join("out");

        let mut cache = HashMap::new();
        css_bundle(
            &src.join("styles/main.css"),
            &src,
            &dist,
            Path::new("styles"),
            &BuildOptions::PROD,
            None,
            &mut cache,
            &mut Vec::new(),
        )
        .unwrap();
        css_bundle(
            &src.join("styles/theme.css"),
            &src,
            &dist,
            Path::new("styles"),
            &BuildOptions::PROD,
            None,
            &mut cache,
            &mut Vec::new(),
        )
        .unwrap();

        let resets = list_names(&dist.join("styles/shared"));
        assert_eq!(
            resets.len(),
            1,
            "expected the shared import bundled once: {resets:?}"
        );

        let mains = list_names(&dist.join("styles"));
        assert_eq!(mains.len(), 2, "expected both parents' outputs: {mains:?}");
        for main_name in &mains {
            let main_code = fs::read_to_string(dist.join("styles").join(main_name)).unwrap();
            assert!(
                main_code.contains(&resets[0]),
                "{main_name} must reference {}: {main_code}",
                resets[0]
            );
        }
    }

    #[test]
    fn css_import_cycle_detected() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(src.join("sub")).unwrap();
        write_css(
            &src.join("a.css"),
            "@import url(\"./sub/b.css\");\nbody{}\n",
        );
        write_css(&src.join("sub/b.css"), "@import url(\"../a.css\");\np{}\n");
        let dist = src.join("out");

        let err = bundle_css(
            &src.join("a.css"),
            &src,
            &dist,
            Path::new(""),
            &BuildOptions::PROD,
        )
        .unwrap_err();
        assert!(err.contains("css import cycle"), "got: {err}");
    }

    #[test]
    fn css_import_missing_target_errs() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        write_css(
            &src.join("styles/main.css"),
            "@import url(\"./nope.css\");\nbody{}\n",
        );
        let dist = src.join("out");

        let err = bundle_css(
            &src.join("styles/main.css"),
            &src,
            &dist,
            Path::new("styles"),
            &BuildOptions::PROD,
        )
        .unwrap_err();
        assert!(err.contains("asset not found"), "got: {err}");
    }

    #[test]
    fn css_import_root_relative_under_base_bundled() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(src.join("styles/sub")).unwrap();
        write_css(
            &src.join("styles/main.css"),
            "@import url(\"/app/styles/sub/reset.css\");\n@import url(\"/other/theme.css\");\nbody{}\n",
        );
        write_css(&src.join("styles/sub/reset.css"), "p { margin: 0; }\n");
        let dist = src.join("out");
        let options = BuildOptions {
            base: Some("/app".into()),
            ..BuildOptions::PROD
        };

        bundle_css(
            &src.join("styles/main.css"),
            &src,
            &dist,
            Path::new("styles"),
            &options,
        )
        .unwrap();

        let resets = list_names(&dist.join("styles/sub"));
        assert_eq!(resets.len(), 1, "expected one reset output: {resets:?}");
        assert!(
            resets[0].starts_with("reset-") && resets[0].ends_with(".css"),
            "{resets:?}"
        );
        let mains = list_names(&dist.join("styles"));
        assert_eq!(mains.len(), 1, "expected one main output: {mains:?}");
        let out_code = fs::read_to_string(dist.join("styles").join(&mains[0])).unwrap();
        // under the base: bundled, rewritten keeping the base prefix
        assert!(
            out_code.contains(&format!("/app/styles/sub/{}", resets[0])),
            "got: {out_code}"
        );
        // outside the base: left verbatim for the browser
        assert!(out_code.contains("/other/theme.css"), "got: {out_code}");
    }

    #[test]
    fn css_import_root_relative_without_base_warns() {
        let dir = tempdir().unwrap();
        let src = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(src.join("styles/sub")).unwrap();
        let main = src.join("styles/main.css");
        write_css(&main, "@import url(\"/styles/sub/reset.css\");\nbody{}\n");
        write_css(&src.join("styles/sub/reset.css"), "p{}\n");
        let dist = src.join("out");

        let mut warnings = Vec::new();
        css_bundle(
            &main,
            &src,
            &dist,
            Path::new("styles"),
            &BuildOptions::PROD,
            None,
            &mut HashMap::new(),
            &mut warnings,
        )
        .unwrap();

        assert_eq!(warnings.len(), 1, "got: {warnings:?}");
        assert!(
            warnings[0].contains("skipping root-relative reference"),
            "got: {}",
            warnings[0]
        );
        assert!(
            warnings[0].contains("/styles/sub/reset.css"),
            "got: {}",
            warnings[0]
        );

        // the import is left verbatim and the target is not bundled
        let mains = list_names(&dist.join("styles"));
        assert_eq!(mains.len(), 1, "{mains:?}");
        let out_code = fs::read_to_string(dist.join("styles").join(&mains[0])).unwrap();
        assert!(
            out_code.contains("/styles/sub/reset.css"),
            "got: {out_code}"
        );
        assert!(
            !dist.join("styles/sub").exists(),
            "target must not be bundled"
        );
    }
}
