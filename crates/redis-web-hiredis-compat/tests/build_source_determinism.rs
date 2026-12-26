#[path = "../build_source.rs"]
mod build_source;

use build_source::{
    existing_candidate_source_dirs, resolve_hiredis_source, source_digest, ResolveError,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

struct TempCheckout {
    root: PathBuf,
}

impl TempCheckout {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "redis-web-hiredis-source-{}-{}-{}",
            std::process::id(),
            label,
            id
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create temp checkout root");
        Self { root }
    }

    fn manifest_dir(&self) -> PathBuf {
        self.root.join("crates/redis-web-hiredis-compat")
    }

    fn vendored_dir(&self) -> PathBuf {
        self.manifest_dir().join("vendor/hiredis")
    }

    fn submodule_dir(&self) -> PathBuf {
        self.root
            .join("subprojects/redispy-hiredis-compat/vendor/hiredis-py/vendor/hiredis")
    }

    fn copy_checked_in_vendor_to(&self, destination: &Path) {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("vendor/hiredis");
        copy_dir(&source, destination);
    }

    fn make_dir(&self, path: &Path, with_source: bool) {
        fs::create_dir_all(path).expect("create candidate dir");
        if with_source {
            fs::write(path.join("hiredis.c"), b"/* hiredis stub */\n").expect("write hiredis.c");
        }
    }
}

impl Drop for TempCheckout {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn copy_dir(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).expect("create copied directory");
    for entry in fs::read_dir(source).expect("read source directory") {
        let entry = entry.expect("directory entry");
        let target = destination.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("copy hiredis file");
        }
    }
}

#[test]
fn exactly_one_vendored_source_resolves_deterministically() {
    let checkout = TempCheckout::new("vendored-only");
    checkout.copy_checked_in_vendor_to(&checkout.vendored_dir());

    let resolved = resolve_hiredis_source(&checkout.manifest_dir(), None)
        .expect("single vendored tree should resolve");
    assert_eq!(resolved.origin, "vendored");
    assert_eq!(
        resolved.path,
        checkout
            .vendored_dir()
            .canonicalize()
            .expect("canonical vendor path")
    );
}

#[test]
fn zero_candidate_sources_fail_with_clear_error() {
    let checkout = TempCheckout::new("zero");
    let error = resolve_hiredis_source(&checkout.manifest_dir(), None)
        .expect_err("missing hiredis sources must fail the build");
    assert!(matches!(error, ResolveError::NoSources { .. }));
    let message = error.to_string();
    assert!(
        message.contains("unable to locate hiredis C sources"),
        "{message}"
    );
    assert!(message.contains("submodule:"), "{message}");
    assert!(message.contains("vendored:"), "{message}");
    assert!(message.contains("REDIS_WEB_HIREDIS_SRC_DIR"), "{message}");
}

#[test]
fn multiple_candidate_sources_fail_with_clear_error() {
    let checkout = TempCheckout::new("ambiguous");
    checkout.copy_checked_in_vendor_to(&checkout.vendored_dir());
    checkout.copy_checked_in_vendor_to(&checkout.submodule_dir());

    let error = resolve_hiredis_source(&checkout.manifest_dir(), None)
        .expect_err("ambiguous hiredis sources must fail the build");
    assert!(matches!(error, ResolveError::Ambiguous { .. }));
    let message = error.to_string();
    assert!(
        message.contains("multiple hiredis C source trees found"),
        "{message}"
    );
    assert!(message.contains("submodule:"), "{message}");
    assert!(message.contains("vendored:"), "{message}");
    assert!(message.contains("REDIS_WEB_HIREDIS_SRC_DIR"), "{message}");
}

#[test]
fn explicit_override_is_exclusive_and_must_exist() {
    let checkout = TempCheckout::new("override");
    checkout.copy_checked_in_vendor_to(&checkout.vendored_dir());
    let override_dir = checkout.root.join("custom-hiredis");
    checkout.make_dir(&override_dir, true);

    let resolved = resolve_hiredis_source(&checkout.manifest_dir(), Some(&override_dir))
        .expect("explicit override should select its source");
    assert_eq!(resolved.origin, "REDIS_WEB_HIREDIS_SRC_DIR");
    assert_eq!(
        resolved.path,
        override_dir
            .canonicalize()
            .expect("canonical override path")
    );

    let missing = checkout.root.join("missing-hiredis");
    let error = resolve_hiredis_source(&checkout.manifest_dir(), Some(&missing))
        .expect_err("missing override must fail instead of silently falling back");
    assert!(matches!(error, ResolveError::OverrideMissing { .. }));
    assert!(error.to_string().contains("REDIS_WEB_HIREDIS_SRC_DIR"));
    assert!(error.to_string().contains("missing-hiredis"));
}

#[test]
fn watched_candidates_skip_missing_paths() {
    let checkout = TempCheckout::new("watch-existing");
    checkout.copy_checked_in_vendor_to(&checkout.vendored_dir());

    let watched = existing_candidate_source_dirs(&checkout.manifest_dir());
    assert_eq!(watched.len(), 1);
    assert_eq!(
        watched[0].canonicalize().expect("canonical watched path"),
        checkout
            .vendored_dir()
            .canonicalize()
            .expect("canonical vendor path")
    );
    assert!(
        !watched.contains(&checkout.submodule_dir()),
        "missing submodule candidate must not be watched or Cargo marks every build dirty"
    );

    let empty = TempCheckout::new("watch-empty");
    assert!(existing_candidate_source_dirs(&empty.manifest_dir()).is_empty());
}

#[test]
fn resolved_vendor_digest_matches_across_clean_checkouts() {
    let first = TempCheckout::new("checkout-a");
    first.copy_checked_in_vendor_to(&first.vendored_dir());
    let second = TempCheckout::new("checkout-b");
    second.copy_checked_in_vendor_to(&second.vendored_dir());

    let first_resolved =
        resolve_hiredis_source(&first.manifest_dir(), None).expect("first clean checkout resolves");
    let second_resolved = resolve_hiredis_source(&second.manifest_dir(), None)
        .expect("second clean checkout resolves");

    assert_eq!(first_resolved.origin, second_resolved.origin);
    assert_eq!(
        first_resolved
            .path
            .strip_prefix(&first.root)
            .expect("relative vendored path"),
        second_resolved
            .path
            .strip_prefix(&second.root)
            .expect("relative vendored path")
    );
    assert_eq!(
        source_digest(&first_resolved.path).expect("hash first checkout"),
        source_digest(&second_resolved.path).expect("hash second checkout")
    );
    assert_eq!(
        source_digest(&first_resolved.path).expect("hash first checkout"),
        source_digest(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("vendor/hiredis")
                .canonicalize()
                .expect("canonical checked-in vendor path")
        )
        .expect("hash checked-in vendor")
    );
}
