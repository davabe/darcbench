//! Synthetic sysfs. No host array, privileged command or block I/O is needed.

use super::{fs, resolve, symlink, Path, Sandbox, ScratchMount, INFO};

fn fixture() -> Sandbox {
    let root = Sandbox::new();
    let sys = &root.0;
    let array = sys.join("devices/virtual/block/md127");
    let md = array.join("md");
    for dir in [
        array.join("slaves"),
        md.join("bitmap"),
        sys.join("block"),
        sys.join("dev/block"),
    ] {
        fs::create_dir_all(dir).unwrap();
    }
    symlink(&array, sys.join("block/md127")).unwrap();
    symlink(&array, sys.join("dev/block/9:127")).unwrap();
    fs::write(array.join("dev"), "9:127\n").unwrap();
    fs::write(array.join("size"), "16384\n").unwrap();
    for (key, value) in [
        ("level", "raid1"),
        ("raid_disks", "2"),
        ("component_size", "8192"),
        ("metadata_version", "1.2"),
        ("consistency_policy", "bitmap"),
        ("bitmap/location", "+8"),
        ("bitmap/metadata", "internal"),
        ("bitmap/chunksize", "65536"),
        ("array_state", "active"),
        ("resync_start", "none"),
        ("degraded", "0"),
        ("sync_action", "idle"),
        ("mismatch_cnt", "0"),
        ("reshape_position", "none"),
    ] {
        fs::write(md.join(key), format!("{value}\n")).unwrap();
    }
    // Create the second slot first. Mix a whole disk with a partition.
    for (slot, name, dev) in [("1", "sdb", "8:16"), ("0", "nvme0n1", "259:1")] {
        let disk = sys.join("devices").join(name);
        fs::create_dir_all(disk.join("slaves")).unwrap();
        fs::write(disk.join("size"), "32768").unwrap();
        symlink(&disk, sys.join("block").join(name)).unwrap();
        let entry = if slot == "0" {
            let part = disk.join("nvme0n1p1");
            fs::create_dir(&part).unwrap();
            fs::write(part.join("start"), "2048").unwrap();
            fs::write(part.join("partition"), "1").unwrap();
            fs::write(part.join("size"), "24576").unwrap();
            part
        } else {
            disk
        };
        fs::write(entry.join("dev"), dev).unwrap();
        symlink(&entry, sys.join("dev/block").join(dev)).unwrap();
        let leaf = entry.file_name().unwrap().to_str().unwrap();
        symlink(&entry, array.join("slaves").join(leaf)).unwrap();
        let role = md.join(format!("dev-{leaf}"));
        fs::create_dir(&role).unwrap();
        symlink(&role, md.join(format!("rd{slot}"))).unwrap();
        symlink(&entry, role.join("block")).unwrap();
        for (key, value) in [
            ("state", "in_sync"),
            ("slot", slot),
            ("offset", "2048"),
            ("size", "9216"),
            ("recovery_start", "none"),
            ("bad_blocks", ""),
            ("unacknowledged_bad_blocks", ""),
        ] {
            fs::write(role.join(key), value).unwrap();
        }
    }
    root
}

fn observe(sys: &Path) -> ScratchMount {
    let table = "42 3 9:127 / /private rw,relatime - ext4 /dev/md/example rw\n";
    resolve(INFO, table, "9:127", sys).unwrap()
}

#[test]
fn both_slots_are_bound_to_their_parent_disks_and_the_array_is_counted_once() {
    let root = fixture();
    let sys = &root.0;
    let target = observe(sys);
    assert!(target.is_mirror());
    assert_eq!(target.extent_bytes(), Some(8 << 20));
    let [a, b, c] = [("sdb", 16 << 20), ("md127", 8 << 20), ("nvme0n1", 16 << 20)];
    assert!(target.matches_inventory([a, b, c]));
    assert!(!target.matches_inventory([a, b]));
    assert!(!target.matches_inventory([a, c]));
    assert!(!target.matches_inventory([a, b, c, a]));
    assert!(!target.matches_inventory([a, b, ("nvme0n1", 12 << 20)]));
    let device = &serde_json::to_value(&target).unwrap()["device"];
    assert_eq!(device["name"], "md127");
    assert_eq!(device["bitmap_chunk_bytes"], 65536);
    let first = &device["raid1"][0];
    assert_eq!(first["extent"]["name"], "nvme0n1");
    assert_eq!(first["extent"]["partition"], 1);
    assert_eq!(first["extent"]["start_bytes"], 1 << 20);
    assert_eq!(first["extent"]["size_bytes"], 12 << 20);
    assert_eq!(first["offset_bytes"], 1 << 20);
    assert_eq!(first["usable_bytes"], 9 << 20);
    assert!(device["raid1"][1]["extent"]["partition"].is_null());
    let md = sys.join("block/md127/md");
    for state in ["clean", "active-idle"] {
        fs::write(md.join("array_state"), state).unwrap();
        assert_eq!(observe(sys), target);
    }
    fs::write(md.join("consistency_policy"), "resync").unwrap();
    fs::write(md.join("bitmap/location"), "none").unwrap();
    let plain = observe(sys);
    assert!(plain.is_mirror());
    assert_ne!(target, plain);
}

#[test]
fn ambiguous_or_unhealthy_arrays_keep_only_the_mount_policy() {
    let root = fixture();
    let sys = &root.0;
    let md = sys.join("block/md127/md");
    let expected = observe(sys).without_device();
    for (key, value) in [
        ("../dev", "9:126"),
        ("../size", "16382"),
        ("level", "raid0"),
        ("raid_disks", "3"),
        ("metadata_version", "external:/private"),
        ("array_state", "readonly"),
        ("sync_action", "resync"),
        ("sync_action", "recover"),
        ("degraded", "1"),
        ("mismatch_cnt", "4"),
        ("resync_start", "12"),
        ("reshape_position", "0"),
        ("component_size", "18446744073709551615"),
        ("consistency_policy", "journal"),
        ("bitmap/location", "file"),
        ("bitmap/chunksize", "334"),
        ("bitmap/metadata", "external"),
        ("rd0/slot", "1"),
        ("rd1/state", "in_sync,write_mostly"),
        ("rd0/state", "faulty"),
        ("rd1/recovery_start", "42"),
        ("rd1/bad_blocks", "4096 8"),
        ("rd0/unacknowledged_bad_blocks", "128 1"),
        ("rd1/size", "8191"),
        ("rd0/size", "12288"),
        ("rd0/offset", "36028797018963967"),
        ("rd0/block/dev", "../private"),
        ("rd1/block/dev", "259:1"),
    ] {
        let path = md.join(key);
        let original = fs::read(&path).unwrap();
        fs::write(&path, value).unwrap();
        assert_eq!(observe(sys), expected, "{key}={value}");
        fs::write(path, original).unwrap();
    }
    let extra = sys.join("block/md127/slaves/extra");
    fs::write(&extra, "").unwrap();
    assert_eq!(observe(sys), expected);
    fs::remove_file(extra).unwrap();
    let slave = sys.join("block/md127/slaves/sdb");
    fs::remove_file(&slave).unwrap();
    symlink(sys.join("block/nvme0n1"), slave).unwrap();
    assert_eq!(observe(sys), expected);
}
