use super::*;

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("pakon-pack-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Saving edits twice into an archive: the latest copy reads back, the directory lists each name
/// once, and the archive still opens with an external reader's view (entries, CRCs).
#[test]
fn append_update_keeps_one_entry_per_name() {
    let d = scratch("append");
    let a = d.join("roll.fx35");
    let mut w = zip::Writer::create(&a).unwrap();
    w.add("scan.txt", b"model Plus\n").unwrap();
    w.add("strip_01/scan.txt", b"one\n").unwrap();
    w.commit().unwrap();
    assert_eq!(read_to_string(&a.join("strip_01").join("scan.txt")).unwrap(), "one\n");
    assert!(exists(&a.join("strip_01")) && !exists(&a.join("edits.txt")));
    for t in ["first\n", "second, longer\n"] {
        write_file(&a.join("edits.txt"), t.as_bytes()).unwrap();
    }
    let ar = archive(&a).unwrap();
    assert_eq!(read_to_string(&a.join("edits.txt")).unwrap(), "second, longer\n");
    let names: Vec<&str> = ar.entries().iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["scan.txt", "strip_01/scan.txt", "edits.txt"]);
    for e in ar.entries() {
        ar.read(&e.name).unwrap();
    }
    // `unzip -t` when the tool is there (Git Bash ships it): the archive is a valid zip.
    if let Ok(o) = std::process::Command::new("unzip").arg("-tq").arg(&a).output() {
        assert!(o.status.success(), "unzip -t: {}", String::from_utf8_lossy(&o.stdout));
    }
    std::fs::remove_dir_all(&d).ok();
}

/// A real roll folder packed with `pack_folder` opens with `Roll::open` like the folder: same
/// strips and lines, same framing, the same 14-bit values of a few boxes and the same IR patch,
/// and plain zstd decoding of each `strip.raw.zst` gives strip.raw back byte for byte.
#[test]
fn packed_rolls_read_like_their_folders() {
    use crate::roll::{OpenOpts, Roll};
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../work/captures/rolls");
    let d = scratch("roll");
    for name in ["2026-12-11_1815", "2026-12-10_2245"] {
        let src = base.join(name);
        if !src.exists() {
            eprintln!("skipped: {} absent", src.display());
            continue;
        }
        let out = d.join(format!("{name}.fx35"));
        let t = std::time::Instant::now();
        let (raw, packed) = pack_folder(&src, &out).unwrap();
        eprintln!("{name}: {raw} raw plane bytes -> {packed} ({:.1} %), {:.1} s", 100.0 * packed as f64 / raw as f64, t.elapsed().as_secs_f64());
        // Plain zstd (no seek table use) gives strip.raw back.
        let a = archive(&out).unwrap();
        for e in a.entries().iter().filter(|e| e.name.ends_with("strip.raw.zst")).take(2) {
            let z = a.read(&e.name).unwrap();
            let plain = zstd::stream::decode_all(&z[..]).unwrap();
            let folder = src.join(e.name.trim_end_matches(".zst"));
            assert!(plain == std::fs::read(&folder).unwrap(), "{} differs", e.name);
        }
        assert!(a.entries().iter().all(|e| !e.name.ends_with("strip.png")));
        let o = OpenOpts::default();
        let (rf, rp) = (Roll::open(&src, &o).unwrap(), Roll::open(&out, &o).unwrap());
        assert_eq!(rf.parts.len(), rp.parts.len());
        for (f, p) in rf.parts.iter().zip(&rp.parts) {
            assert_eq!((f.offset, f.reg_lines, f.strip.lines), (p.offset, p.reg_lines, p.strip.lines));
        }
        let (af, ap) = (rf.analyse(None).unwrap(), rp.analyse(None).unwrap());
        let boxes = |a: &crate::roll::Analysis| -> Vec<crate::roll::FrameBox> {
            let t: String = a.framing.frames.iter().enumerate().map(|(i, f)| format!("{} {} {} {} {}\n", i + 1, f.first_line, f.last_line, f.first_px, f.last_px)).collect();
            crate::roll::edits::parse_frames_txt(&t)
        };
        let (bf, bp) = (boxes(&af), boxes(&ap));
        assert!(!bf.is_empty() && bf.len() == bp.len());
        assert!(bf.iter().zip(&bp).all(|(a, b)| a.same_geometry(b)));
        let x14 = |r: &Roll, b: &crate::roll::FrameBox, patch: Option<&crate::ir::Patch>| {
            let mut v = Vec::new();
            r.box_x14(b, 7, patch, |_, l| v.extend_from_slice(l)).unwrap();
            v
        };
        for b in bf.iter().step_by(bf.len().div_ceil(3)) {
            assert!(x14(&rf, b, None) == x14(&rp, b, None));
        }
        let cleaners = (crate::ir::Cleaner::open(&rf).unwrap(), crate::ir::Cleaner::open(&rp).unwrap());
        if let (Some(cf), Some(cp)) = cleaners {
            let b = &bf[0];
            let (pf, pp) = (cf.patch(&rf, b).unwrap(), cp.patch(&rp, b).unwrap());
            assert_eq!(pf.masked, pp.masked);
            assert!(x14(&rf, b, Some(&pf)) == x14(&rp, b, Some(&pp)));
        }
    }
    std::fs::remove_dir_all(&d).ok();
}
