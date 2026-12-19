//! senpi#7528: a recursive search neither reports nor counts a protected identity file or a hard link to it.
#![cfg(unix)]

use maho_grep::{search_guarded, CancelToken, GrepOptions};
use std::fs;

#[test]
fn search_guarded_drops_an_identity_and_its_hard_link_before_it_counts_the_walk() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::create_dir(root.join("svc")).unwrap();
    let identity = root.join("svc/device-identity.json");
    fs::write(&identity, "needle in the identity\n").unwrap();
    fs::hard_link(&identity, root.join("alias.txt")).unwrap();
    fs::write(root.join("plain.txt"), "needle in a normal file\n").unwrap();
    let identities = vec![identity.to_str().unwrap().to_owned()];
    let root = root.to_str().unwrap().to_owned();
    let options = GrepOptions {
        pattern: "needle".into(),
        paths: vec![root.clone()],
        cwd: root,
        ..GrepOptions::default()
    };

    let result = search_guarded(&options, &CancelToken::new(None), &identities, &[]).unwrap();

    let paths: Vec<_> = result.matches.iter().map(|row| row.path.as_str()).collect();
    assert_eq!(paths, ["plain.txt"]);
    assert_eq!((result.files_searched, result.files_total), (1, Some(1)));
    assert!(result.warnings.is_empty());
}
