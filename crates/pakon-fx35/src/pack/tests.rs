use super::*;

/// Saving edits twice into an archive: the latest copy reads back, the directory lists each name
/// once, and the archive still opens with an external reader's view (entries, CRCs).
#[test]
fn append_update_keeps_one_entry_per_name() {
    let d = scratch("pack-append");
    let a = d.join("roll.fx35");
    let mut w = zip::Writer::create(&a).unwrap();
    w.add("scan.toml", b"model Plus\n").unwrap();
    w.add("strip_01/scan.toml", b"one\n").unwrap();
    w.commit().unwrap();
    assert_eq!(read_to_string(&a.join("strip_01").join("scan.toml")).unwrap(), "one\n");
    assert!(exists(&a.join("strip_01")) && !exists(&a.join("edits.toml")));
    // Only archives: a path outside a packed roll neither exists nor takes writes.
    assert!(!exists(&d.join("scan.toml")) && write_file(&d.join("edits.toml"), b"x").is_err());
    for t in ["first\n", "second, longer\n"] {
        write_file(&a.join("edits.toml"), t.as_bytes()).unwrap();
    }
    let ar = archive(&a).unwrap();
    assert_eq!(read_to_string(&a.join("edits.toml")).unwrap(), "second, longer\n");
    let names: Vec<&str> = ar.entries().iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["scan.toml", "strip_01/scan.toml", "edits.toml"]);
    for e in ar.entries() {
        ar.read(&e.name).unwrap();
    }
    // `unzip -t` when the tool is there (Git Bash ships it): the archive is a valid zip.
    if let Ok(o) = std::process::Command::new("unzip").arg("-tq").arg(&a).output() {
        assert!(o.status.success(), "unzip -t: {}", String::from_utf8_lossy(&o.stdout));
    }
    assert_eq!(beside(&a.join("strip_01"), "frames"), d.join("roll_frames").join("strip_01"));
    std::fs::remove_dir_all(&d).ok();
}
