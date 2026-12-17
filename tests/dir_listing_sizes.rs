#![forbid(unsafe_code)]
#![deny(warnings)]
#![deny(rust_2018_idioms)]
#![deny(dead_code)]

#[cfg(feature = "directory-listing")]
#[cfg(test)]
mod tests {
    use headers::HeaderMap;
    use http::Method;
    use http_body_util::BodyExt;
    use serde::Deserialize;
    use std::fs;
    use std::path::{Path, PathBuf};

    use static_web_server::{
        directory_listing::{DirListFmt, DirSizes, DirSizesOpts},
        static_files::{self, HandleOpts},
    };

    #[derive(Deserialize, Debug, PartialEq)]
    struct FileEntry {
        name: String,
        r#type: String,
        size: Option<u64>,
    }

    const OPTS: DirSizesOpts = DirSizesOpts {
        include_hidden: false,
        follow_symlinks: true,
    };

    fn write(path: &Path, len: usize) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![b'x'; len]).unwrap();
    }

    /// A root with `docs/` (1536 bytes in total), `docs/api/` (512 bytes), and a 3-byte file.
    fn fixture_root() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        write(&tmp.path().join("file.txt"), 3);
        write(&tmp.path().join("docs/guide.txt"), 1024);
        write(&tmp.path().join("docs/api/ref.txt"), 512);
        tmp
    }

    fn compute(root: &Path) -> DirSizes {
        DirSizes::compute(&[root.canonicalize().unwrap()], OPTS).unwrap()
    }

    async fn listing(
        base_path: &PathBuf,
        uri_path: &str,
        uri_query: Option<&str>,
        format: &DirListFmt,
        sizes: Option<&DirSizes>,
    ) -> String {
        let resp =
            listing_response(&Method::GET, base_path, uri_path, format, sizes, uri_query).await;
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(body.to_vec()).unwrap()
    }

    async fn listing_response(
        method: &Method,
        base_path: &PathBuf,
        uri_path: &str,
        format: &DirListFmt,
        sizes: Option<&DirSizes>,
        uri_query: Option<&str>,
    ) -> http::Response<static_web_server::body::Body> {
        let result = static_files::handle(&HandleOpts {
            method,
            headers: &HeaderMap::new(),
            base_path,
            uri_path,
            uri_query,
            rewritten_from: None,
            #[cfg(feature = "mem-cache")]
            memory_cache: None,
            dir_listing: true,
            dir_listing_order: 6,
            dir_listing_format: format,
            dir_listing_sizes: sizes,
            redirect_trailing_slash: true,
            compression_static: false,
            etag: true,
            include_hidden: false,
            follow_symlinks: true,
            index_files: &[],
            #[cfg(feature = "directory-listing-download")]
            dir_listing_download: &[],
        })
        .await
        .expect("listing should succeed");
        assert_eq!(result.resp.status(), 200);
        result.resp
    }

    async fn json_listing(
        base_path: &PathBuf,
        uri_path: &str,
        uri_query: Option<&str>,
        sizes: Option<&DirSizes>,
    ) -> Vec<FileEntry> {
        let body = listing(base_path, uri_path, uri_query, &DirListFmt::Json, sizes).await;
        serde_json::from_str(&body).unwrap()
    }

    fn entry(entries: &[FileEntry], name: &str) -> Option<u64> {
        entries
            .iter()
            .find(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("no entry {name} in {entries:?}"))
            .size
    }

    #[tokio::test]
    async fn dir_listing_sizes_json_shows_recursive_dir_sizes() {
        let tmp = fixture_root();
        // Not canonicalized: on macOS the temporary directory is behind the `/var` symlink
        let base_path = tmp.path().to_path_buf();
        let sizes = compute(&base_path);

        let entries = json_listing(&base_path, "/", None, Some(&sizes)).await;
        assert_eq!(entry(&entries, "docs"), Some(1536));
        assert_eq!(entry(&entries, "file.txt"), Some(3));

        let entries = json_listing(&base_path, "/docs/", None, Some(&sizes)).await;
        assert_eq!(entry(&entries, "api"), Some(512));
        assert_eq!(entry(&entries, "guide.txt"), Some(1024));
    }

    #[tokio::test]
    async fn dir_listing_sizes_disabled_shows_no_dir_size() {
        let tmp = fixture_root();
        let base_path = tmp.path().to_path_buf();

        let entries = json_listing(&base_path, "/", None, None).await;
        assert_eq!(entry(&entries, "docs"), None);
        assert_eq!(entry(&entries, "file.txt"), Some(3));

        let empty = DirSizes::default();
        let entries = json_listing(&base_path, "/", None, Some(&empty)).await;
        assert_eq!(entry(&entries, "docs"), None);
    }

    #[tokio::test]
    async fn dir_listing_sizes_sort_by_size_orders_dirs() {
        let tmp = fixture_root();
        write(&tmp.path().join("big.bin"), 4096);
        let base_path = tmp.path().to_path_buf();
        let sizes = compute(&base_path);

        let entries = json_listing(&base_path, "/", Some("sort=5"), Some(&sizes)).await;
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["big.bin", "docs", "file.txt"]);
    }

    #[tokio::test]
    async fn dir_listing_sizes_html_shows_dir_size() {
        let tmp = fixture_root();
        let base_path = tmp.path().to_path_buf();
        let sizes = compute(&base_path);

        let body = listing(&base_path, "/", None, &DirListFmt::Html, Some(&sizes)).await;
        assert!(body.contains("1.50 KiB"), "{body}");

        let body = listing(&base_path, "/", None, &DirListFmt::Html, None).await;
        assert!(!body.contains("1.50 KiB"), "{body}");
    }

    #[tokio::test]
    async fn dir_listing_sizes_hidden_files_are_not_counted() {
        let tmp = fixture_root();
        write(&tmp.path().join("docs/.secret"), 100_000);
        let base_path = tmp.path().to_path_buf();
        let sizes = compute(&base_path);

        let entries = json_listing(&base_path, "/", None, Some(&sizes)).await;
        assert_eq!(entry(&entries, "docs"), Some(1536));
    }

    #[tokio::test]
    async fn dir_listing_sizes_head_matches_get_length() {
        let tmp = fixture_root();
        let base_path = tmp.path().to_path_buf();
        let sizes = compute(&base_path);

        for format in [DirListFmt::Html, DirListFmt::Json] {
            let get = listing(&base_path, "/", None, &format, Some(&sizes)).await;
            let head =
                listing_response(&Method::HEAD, &base_path, "/", &format, Some(&sizes), None).await;
            assert_eq!(head.headers()["content-length"], get.len().to_string());
            let body = head.into_body().collect().await.unwrap().to_bytes();
            assert!(body.is_empty(), "HEAD must have no body");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dir_listing_sizes_inside_symlinked_dir() {
        let tmp = fixture_root();
        write(&tmp.path().join("docs/api/v2/spec.txt"), 64);
        std::os::unix::fs::symlink(tmp.path().join("docs"), tmp.path().join("docs-link")).unwrap();
        let base_path = tmp.path().canonicalize().unwrap();
        let sizes = compute(&base_path);

        // The listed directory is reached through the link, so it is found by its target
        let entries = json_listing(&base_path, "/docs-link/", None, Some(&sizes)).await;
        assert_eq!(entry(&entries, "api"), Some(576));
        let entries = json_listing(&base_path, "/docs-link/api/", None, Some(&sizes)).await;
        assert_eq!(entry(&entries, "v2"), Some(64));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dir_listing_sizes_symlinked_dir_shows_target_size() {
        let tmp = fixture_root();
        std::os::unix::fs::symlink(tmp.path().join("docs/api"), tmp.path().join("api-link"))
            .unwrap();
        let base_path = tmp.path().to_path_buf();
        let sizes = compute(&base_path);

        let entries = json_listing(&base_path, "/", None, Some(&sizes)).await;
        assert_eq!(entry(&entries, "api-link"), Some(512));
        let entries = json_listing(&base_path, "/docs/", None, Some(&sizes)).await;
        assert_eq!(entry(&entries, "api"), Some(512));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dir_listing_sizes_symlink_into_hidden_dir_shows_sizes_and_keeps_hidden_dir_unlisted() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join(".backing/store/data/file.bin"), 1024);
        write(&root.join(".backing/store/data/sub/part.bin"), 512);
        write(&root.join(".backing/store/data/.hidden.bin"), 4096);
        write(&root.join(".backing/store/unlinked/skip.bin"), 8192);
        fs::create_dir(root.join("public")).unwrap();
        std::os::unix::fs::symlink(root.join(".backing/store/data"), root.join("public/data"))
            .unwrap();

        let base_path = root.to_path_buf();
        let sizes = compute(&base_path);

        let entries = json_listing(&base_path, "/", None, Some(&sizes)).await;
        assert_eq!(entry(&entries, "public"), Some(1536));
        assert!(
            !entries.iter().any(|e| e.name == ".backing"),
            "hidden backing directory must not be listed: {entries:?}"
        );

        let entries = json_listing(&base_path, "/public/", None, Some(&sizes)).await;
        assert_eq!(entry(&entries, "data"), Some(1536));

        let entries = json_listing(&base_path, "/public/data/", None, Some(&sizes)).await;
        assert_eq!(entry(&entries, "sub"), Some(512));
        assert_eq!(entry(&entries, "file.bin"), Some(1024));

        // Bridge ancestors expose no size through `DirSizes::get` either
        let canonical = root.canonicalize().unwrap();
        assert_eq!(sizes.get(&canonical, &canonical.join(".backing")), None);
        assert_eq!(
            sizes.get(&canonical, &canonical.join(".backing/store")),
            None
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dir_listing_sizes_symlinked_file_counts_once() {
        let tmp = fixture_root();
        let root = tmp.path();
        std::os::unix::fs::symlink(root.join("docs/guide.txt"), root.join("docs/guide-link"))
            .unwrap();
        fs::create_dir(root.join("bundle")).unwrap();
        for name in ["a", "b"] {
            std::os::unix::fs::symlink(
                root.join("docs/api/ref.txt"),
                root.join("bundle").join(name),
            )
            .unwrap();
        }
        let base_path = root.to_path_buf();
        let sizes = compute(&base_path);

        let entries = json_listing(&base_path, "/", None, Some(&sizes)).await;
        assert_eq!(entry(&entries, "docs"), Some(1536));
        assert_eq!(entry(&entries, "bundle"), Some(512));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dir_listing_sizes_nested_root_lists_its_own_sizes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let site = root.join("site");
        write(&root.join("shared/s.bin"), 100);
        fs::create_dir_all(site.join("z")).unwrap();
        std::os::unix::fs::symlink(root.join("shared"), site.join("z/to-shared")).unwrap();
        let sizes = DirSizes::compute(&[root.clone(), site.clone()], OPTS).unwrap();

        let entries = json_listing(&root, "/site/", None, Some(&sizes)).await;
        assert_eq!(entry(&entries, "z"), Some(100));
        // Served as a root of its own, `site` refuses the link that leaves it
        let entries = json_listing(&site, "/", None, Some(&sizes)).await;
        assert_eq!(entry(&entries, "z"), Some(0));
    }
}
