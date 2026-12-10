use std::cell::RefCell;
use std::fs;

use windows::Win32::Foundation::{E_ABORT, E_INVALIDARG};

use super::*;

const PSO: &str = "0123456789abcdef0123456789abcdef";
const A: WindowsIdentity = WindowsIdentity {
    adapter: [0xA1; 32],
    driver: 10,
    pix: false,
};
const BLOB_A: &[u8] = b"driver blob made by A";
const BLOB_B: &[u8] = b"driver blob made by B";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        // The clock alone is not enough: tests that start on other threads
        // in the same tick got one folder, and the first to end deleted it
        // under the others (a blob read back as compiled). The count makes
        // each name this process's own.
        static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("larp-pso-test-{}-{nonce}-{seq}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Tests run on many threads, and each `Scratch` has to be its own: two
/// tests that start in the same clock tick must not share (and then delete)
/// one folder.
#[test]
fn scratch_folders_made_at_once_on_many_threads_are_all_different() {
    const THREADS: usize = 16;
    for _ in 0..50 {
        let start = std::sync::Barrier::new(THREADS);
        let paths: Vec<PathBuf> = std::thread::scope(|s| {
            let made: Vec<_> = (0..THREADS)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        let scratch = Scratch::new();
                        let path = scratch.0.clone();
                        std::mem::forget(scratch);
                        path
                    })
                })
                .collect();
            made.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let mut unique = paths.clone();
        unique.sort();
        unique.dedup();
        for path in &unique {
            let _ = fs::remove_dir_all(path);
        }
        assert_eq!(unique.len(), paths.len(), "two scratch folders got one name");
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Call<T> {
    Accepted(T),
    Rejected(T),
    Compiled,
}

#[derive(Default)]
struct Driver(RefCell<Vec<Call<Vec<u8>>>>);

impl Driver {
    fn request(&self, store: &Store, own: &[u8], warmup: bool) -> bool {
        let (result, skipped) = unless_on_disk(warmup, || {
            pipeline_in(
                Some(store),
                PSO,
                "graphics",
                |cached| {
                    let mut calls = self.0.borrow_mut();
                    match cached {
                        Some(cached) if cached == own => {
                            calls.push(Call::Accepted(cached.to_vec()))
                        }
                        Some(cached) => {
                            calls.push(Call::Rejected(cached.to_vec()));
                            return Err(E_INVALIDARG.into());
                        }
                        None => calls.push(Call::Compiled),
                    }
                    Ok(Arc::<[u8]>::from(own))
                },
                |pso| Ok(pso.clone()),
            )
        });
        if skipped {
            assert_eq!(result.unwrap_err().code(), E_ABORT);
        } else {
            assert_eq!(&*result.unwrap(), own);
        }
        skipped
    }

    fn assert_calls(&self, expected: &[Call<&[u8]>]) {
        let calls = self.0.take();
        let actual: Vec<_> = calls
            .iter()
            .map(|call| match call {
                Call::Accepted(blob) => Call::Accepted(blob.as_slice()),
                Call::Rejected(blob) => Call::Rejected(blob.as_slice()),
                Call::Compiled => Call::Compiled,
            })
            .collect();
        assert_eq!(actual, expected);
    }
}

/// The in-process retention cap tests give their stores: the default's,
/// whatever `LARP_PIPELINE_BLOBS_MEMORY_MB` says in the environment.
const CAP: u64 = RETAINED_MB_DEFAULT << 20;

fn disk(root: &Path, identity: WindowsIdentity) -> Store {
    Store::new(root, Scope::NativeWindows(Some(identity)), CAP)
}

fn entry(store: &Store) -> PathBuf {
    path_of(store.entries.as_deref().unwrap(), PSO)
}

/// How long the writer may take to finish a store's entries before the
/// test calls it hung. Only a guard against a hang: the writer is one
/// thread below normal priority behind every test's entries, which a
/// loaded runner has taken more than 5 s to reach, so no test asserts how
/// soon an entry is written.
const HANG_GUARD: Duration = Duration::from_secs(120);

/// Waits until the writer has finished with every entry `store` gave it
/// (it takes each off `store.pending` once written, or once its write
/// failed), then asserts that the entry on disk is `blob`.
fn await_persistence(store: &Store, blob: &[u8]) {
    let path = entry(store);
    let began = Instant::now();
    while !store.pending.lock().unwrap().is_empty() {
        assert!(
            began.elapsed() < HANG_GUARD,
            "the writer still had {path:?} after {HANG_GUARD:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let bytes = [header(blob).as_slice(), blob].concat();
    assert!(
        fs::read(&path).is_ok_and(|actual| actual == bytes),
        "entry did not reach disk: {path:?}"
    );
}

#[test]
fn resident_warmup_materializes_a_graphics_blob_that_default_warmup_skips() {
    use super::super::make::Pending;

    let scratch = Scratch::new();
    let driver = Driver::default();
    let first_run = disk(&scratch.0, A);
    assert!(!driver.request(&first_run, BLOB_A, true));
    driver.assert_calls(&[Call::Compiled]);
    await_persistence(&first_run, BLOB_A);
    drop(first_run);

    let store = disk(&scratch.0, A);
    let default = Pending::new(Vec::new(), None);
    assert!(driver.request(&store, BLOB_A, default.needs_blob_only(false)));
    driver.assert_calls(&[]);
    assert!(default.release_if_unasked(false));

    let resident = Pending::new(Vec::new(), None);
    assert!(!driver.request(&store, BLOB_A, resident.needs_blob_only(true)));
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);
    assert!(!resident.release_if_unasked(true));
}

fn a_b_a(identity_b: WindowsIdentity) {
    let scratch = Scratch::new();
    let driver = Driver::default();

    let a = disk(&scratch.0, A);
    assert!(
        !driver.request(&a, BLOB_A, true),
        "A's initial warmup must miss"
    );
    driver.assert_calls(&[Call::Compiled]);
    await_persistence(&a, BLOB_A);
    drop(a);

    let b = disk(&scratch.0, identity_b);
    assert!(
        !b.on_disk(PSO),
        "A's on-disk blob must not be a warmup hit for B"
    );
    assert!(!driver.request(&b, BLOB_B, true));
    driver.assert_calls(&[Call::Compiled]);
    await_persistence(&b, BLOB_B);
    drop(b);

    // Reopen with empty in-memory queues. Both entries must survive on disk.
    let a = disk(&scratch.0, A);
    let b = disk(&scratch.0, identity_b);
    for (store, blob) in [(&a, BLOB_A), (&b, BLOB_B)] {
        assert!(
            driver.request(store, blob, true),
            "warmup must find this configuration's file"
        );
        driver.assert_calls(&[]);
        assert!(!driver.request(store, blob, false));
        driver.assert_calls(&[Call::Accepted(blob)]);
    }
}

#[test]
fn adapter_change_preserves_both_blob_sets() {
    a_b_a(WindowsIdentity {
        adapter: [0xB2; 32],
        ..A
    });
}

#[test]
fn driver_change_preserves_both_blob_sets() {
    a_b_a(WindowsIdentity { driver: 20, ..A });
}

#[test]
fn pix_change_preserves_both_blob_sets() {
    a_b_a(WindowsIdentity { pix: true, ..A });
}

#[test]
fn legacy_windows_blobs_are_ignored_and_incomplete_identity_reuses_only_memory() {
    let scratch = Scratch::new();
    let driver = Driver::default();
    let legacy_blobs = [
        ("blobs", b"legacy default blob".as_slice()),
        ("blobs-pix", b"legacy PIX blob".as_slice()),
    ];
    for (folder, blob) in legacy_blobs {
        write(&scratch.0.join(folder), PSO, blob, false);
    }

    let memory = Store::new(&scratch.0, Scope::NativeWindows(None), CAP);
    assert!(memory.entries.is_none());
    assert!(!driver.request(&memory, BLOB_A, true));
    driver.assert_calls(&[Call::Compiled]);
    assert!(driver.request(&memory, BLOB_A, true));
    assert!(!driver.request(&memory, BLOB_A, false));
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);
    drop(memory);

    let next_process = Store::new(&scratch.0, Scope::NativeWindows(None), CAP);
    assert!(!next_process.on_disk(PSO));
    assert_eq!(
        fs::read_dir(&scratch.0).unwrap().count(),
        legacy_blobs.len()
    );
    assert!(!driver.request(&next_process, BLOB_B, false));
    driver.assert_calls(&[Call::Compiled]);

    for pix in [false, true] {
        let store = disk(&scratch.0, WindowsIdentity { pix, ..A });
        assert!(!driver.request(&store, BLOB_A, true));
        driver.assert_calls(&[Call::Compiled]);
        await_persistence(&store, BLOB_A);
    }
    for (folder, blob) in legacy_blobs {
        assert_eq!(
            fs::read(path_of(&scratch.0.join(folder), PSO)).unwrap(),
            [header(blob).as_slice(), blob].concat()
        );
    }
}

#[test]
fn corrupt_or_refused_blob_is_repaired_once_and_other_scope_stays_warm() {
    let scratch = Scratch::new();
    let driver = Driver::default();
    let identity_b = WindowsIdentity { driver: 20, ..A };
    for (identity, blob) in [(A, BLOB_A), (identity_b, BLOB_B)] {
        let store = disk(&scratch.0, identity);
        driver.request(&store, blob, false);
        driver.assert_calls(&[Call::Compiled]);
        await_persistence(&store, blob);
    }

    let a = disk(&scratch.0, A);
    let path = entry(&a);
    let mut broken = fs::read(&path).unwrap();
    broken[HEADER] ^= 1;
    fs::write(&path, broken).unwrap();
    assert!(
        a.on_disk(PSO),
        "prewarm stat still sees a file of the expected size"
    );
    driver.request(&a, BLOB_A, false);
    driver.assert_calls(&[Call::Compiled]); // The failed checksum stopped the driver call.
    await_persistence(&a, BLOB_A);
    drop(a);

    let a = disk(&scratch.0, A);
    driver.request(&a, BLOB_A, false);
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);

    let incompatible = b"intact blob the test driver will reject";
    write(a.entries.as_deref().unwrap(), PSO, incompatible, true);
    driver.request(&a, BLOB_A, false);
    driver.assert_calls(&[Call::Rejected(incompatible), Call::Compiled]);
    await_persistence(&a, BLOB_A);
    drop(a);

    let a = disk(&scratch.0, A);
    let b = disk(&scratch.0, identity_b);
    driver.request(&a, BLOB_A, false);
    driver.request(&b, BLOB_B, false);
    driver.assert_calls(&[Call::Accepted(BLOB_A), Call::Accepted(BLOB_B)]);
}

#[test]
fn wine_preserves_existing_blob_paths_and_reads() {
    let scratch = Scratch::new();
    let driver = Driver::default();
    let build = "0123456789abcdef";
    for (pix, vkd3d, folder) in [
        (false, None, "blobs"),
        (false, Some(build), "blobs-0123456789abcdef"),
        (true, Some(build), "blobs-pix"),
    ] {
        let legacy = scratch.0.join(folder);
        write(&legacy, PSO, BLOB_A, false);
        let store = Store::new(&scratch.0, Scope::Wine { pix, vkd3d }, CAP);
        assert_eq!(store.entries.as_deref(), Some(legacy.as_path()));
        assert!(driver.request(&store, BLOB_A, true));
        driver.assert_calls(&[]);
        driver.request(&store, BLOB_A, false);
        driver.assert_calls(&[Call::Accepted(BLOB_A)]);
    }
}

fn retained_names(retained: &Retained) -> Vec<&str> {
    retained.order.iter().map(|(name, _)| name.as_str()).collect()
}

/// The ledger matches the map: the same names, and bytes the sum of both.
fn assert_ledger(map: &HashMap<String, Arc<[u8]>>, retained: &Retained) {
    let mut names = retained_names(retained);
    names.sort_unstable();
    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(names, keys);
    let ledger: u64 = retained.order.iter().map(|(_, len)| *len as u64).sum();
    let held: u64 = map.values().map(|blob| blob.len() as u64).sum();
    assert_eq!(retained.bytes, ledger);
    assert_eq!(retained.bytes, held);
}

fn blob(len: usize) -> Arc<[u8]> {
    vec![0xAB; len].into()
}

#[test]
fn retained_blobs_evict_oldest_first_within_the_cap() {
    let (mut map, mut retained) = (HashMap::new(), Retained::default());
    retain(&mut map, &mut retained, "a", blob(4), 10);
    retain(&mut map, &mut retained, "b", blob(4), 10);
    assert_eq!(retained_names(&retained), ["a", "b"]);
    assert_eq!(retained.bytes, 8);
    retain(&mut map, &mut retained, "c", blob(4), 10);
    assert_eq!(retained_names(&retained), ["b", "c"]);
    assert!(!map.contains_key("a"));
    assert_ledger(&map, &retained);
    // Exactly at the cap stays.
    retain(&mut map, &mut retained, "d", blob(2), 10);
    assert_eq!(retained_names(&retained), ["b", "c", "d"]);
    assert_eq!(retained.bytes, 10);
    // One that needs two evicted.
    retain(&mut map, &mut retained, "e", blob(7), 10);
    assert_eq!(retained_names(&retained), ["d", "e"]);
    assert_eq!(retained.bytes, 9);
    assert_ledger(&map, &retained);
}

#[test]
fn a_retained_blob_replaced_is_counted_once_and_as_the_newest() {
    let (mut map, mut retained) = (HashMap::new(), Retained::default());
    retain(&mut map, &mut retained, "a", blob(4), 10);
    retain(&mut map, &mut retained, "b", blob(4), 10);
    let replacement = blob(3);
    retain(&mut map, &mut retained, "a", replacement.clone(), 10);
    assert_eq!(retained_names(&retained), ["b", "a"]);
    assert_eq!(retained.bytes, 7);
    assert!(Arc::ptr_eq(&map["a"], &replacement));
    assert_ledger(&map, &retained);
    // The oldest is now "b", not the replaced "a".
    retain(&mut map, &mut retained, "c", blob(4), 10);
    assert_eq!(retained_names(&retained), ["a", "c"]);
    assert_ledger(&map, &retained);
    // The same name again and again never drifts.
    for len in [1, 5, 2, 6] {
        retain(&mut map, &mut retained, "c", blob(len), 10);
        assert_ledger(&map, &retained);
    }
    assert_eq!(retained_names(&retained), ["a", "c"]);
    assert_eq!(retained.bytes, 9);
}

#[test]
fn a_blob_over_the_cap_is_not_retained_and_drops_the_one_it_replaces() {
    let (mut map, mut retained) = (HashMap::new(), Retained::default());
    retain(&mut map, &mut retained, "a", blob(4), 10);
    retain(&mut map, &mut retained, "big", blob(11), 10);
    assert_eq!(retained_names(&retained), ["a"]);
    assert!(!map.contains_key("big"));
    // A refused blob's replacement too large: the refused one goes as well.
    retain(&mut map, &mut retained, "a", blob(11), 10);
    assert!(map.is_empty());
    assert_eq!(retained.bytes, 0);
    assert_ledger(&map, &retained);
}

#[test]
fn a_cap_of_zero_retains_nothing() {
    let (mut map, mut retained) = (HashMap::new(), Retained::default());
    retain(&mut map, &mut retained, "a", blob(4), 0);
    retain(&mut map, &mut retained, "empty", blob(0), 0);
    assert!(map.is_empty());
    assert!(retained.order.is_empty());
    assert_eq!(retained.bytes, 0);
}

/// The cap a store is given is the one it keeps to, whatever the
/// environment says (`retained_cap_now` is read only for the run's store):
/// with 0, a store without a folder reuses nothing, and with room, the same
/// store reuses its blob.
#[test]
fn a_process_store_keeps_to_the_cap_it_is_given() {
    let scratch = Scratch::new();
    let driver = Driver::default();
    let none = Store::new(&scratch.0, Scope::NativeWindows(None), 0);
    assert!(none.entries.is_none());
    for _ in 0..2 {
        assert!(!driver.request(&none, BLOB_A, true), "nothing retained to pass over for");
        driver.assert_calls(&[Call::Compiled]);
        assert!(!none.on_disk(PSO));
    }
    assert!(none.pending.lock().unwrap().is_empty());

    let room = Store::new(&scratch.0, Scope::NativeWindows(None), BLOB_A.len() as u64);
    assert!(!driver.request(&room, BLOB_A, true));
    driver.assert_calls(&[Call::Compiled]);
    assert!(room.on_disk(PSO));
    assert!(driver.request(&room, BLOB_A, true), "retained: passed over");
    assert!(!driver.request(&room, BLOB_A, false));
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);
}

#[test]
fn retained_cap_reads_megabytes_with_a_default() {
    assert_eq!(retained_cap(None), RETAINED_MB_DEFAULT << 20);
    assert_eq!(retained_cap(Some("not a number")), RETAINED_MB_DEFAULT << 20);
    assert_eq!(retained_cap(Some(" 16 ")), 16 << 20);
    assert_eq!(retained_cap(Some("0")), 0);
    assert_eq!(retained_cap(Some(&u64::MAX.to_string())), u64::MAX);
}

#[test]
fn pipeline_blobs_switch_turns_off_only_on_zero_or_off() {
    assert!(blobs_switch(None));
    assert!(blobs_switch(Some("1")));
    assert!(blobs_switch(Some("")));
    assert!(!blobs_switch(Some("0")));
    assert!(!blobs_switch(Some(" 0 ")));
    assert!(!blobs_switch(Some("OFF")));
}

#[test]
fn prepare_host_skips_vkd3d_app_cache_when_blobs_are_off() {
    assert_eq!(vkd3d_app_cache_config(true, true, false, ""), None);
    assert_eq!(vkd3d_app_cache_config(true, true, false, "no_descriptor_heap"), None);
    assert_eq!(vkd3d_app_cache_config(false, true, true, ""), None);
    assert_eq!(vkd3d_app_cache_config(true, false, true, ""), None);
    assert_eq!(vkd3d_app_cache_config(true, true, true, ""), Some(APP_CACHE.to_owned()));
    assert_eq!(
        vkd3d_app_cache_config(true, true, true, "no_descriptor_heap"),
        Some(format!("no_descriptor_heap,{APP_CACHE}"))
    );
    assert_eq!(vkd3d_app_cache_config(true, true, true, "no_descriptor_heap,pipeline_library_app_cache"), None);
}

/// The only user of [`in_play`] among the tests, so no other test writes
/// these counters.
#[test]
fn in_play_splits_creations_from_their_blob_and_compiled() {
    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    let driver = Driver::default();
    let (before_from_blob, before_compiled) = in_play_counts();

    // No entry yet: compiled without one, its blob kept for the next.
    in_play(|| driver.request(&store, BLOB_A, false));
    // The kept blob: created from it.
    in_play(|| driver.request(&store, BLOB_A, false));
    driver.assert_calls(&[Call::Compiled, Call::Accepted(BLOB_A)]);

    let (from_blob, compiled) = in_play_counts();
    assert_eq!(compiled.n, before_compiled.n + 1);
    assert_eq!(from_blob.n, before_from_blob.n + 1);
    assert!(compiled.total_ms >= before_compiled.total_ms);
    assert!(from_blob.total_ms >= before_from_blob.total_ms);

    // Outside `in_play` a creation is not counted.
    driver.request(&store, BLOB_A, false);
    driver.assert_calls(&[Call::Accepted(BLOB_A)]);
    assert_eq!(in_play_counts(), (from_blob, compiled));
}

/// An entry's file as [`write`] writes it, for a blob of `len` bytes.
fn entry_file(len: usize) -> Vec<u8> {
    let blob = vec![7u8; len];
    [&header(&blob)[..], &blob].concat()
}

/// The folder `identity` keeps its entries in, made with one entry of a
/// blob of `len` bytes ([`HEADER`] more on disk).
fn folder_of(root: &Path, identity: WindowsIdentity, len: usize) -> PathBuf {
    let dir = root.join(native_folder(identity.adapter, identity.driver, identity.pix));
    put(&path_of(&dir, PSO), &entry_file(len));
    dir
}

/// Writes `bytes` to `path`, making its folders.
fn put(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

/// An older driver's folder of `A`'s under `root`.
fn older(root: &Path, driver: u64) -> PathBuf {
    root.join(native_folder(A.adapter, driver, A.pix))
}

/// Two more entries' names in [`PSO`]'s two-digit folder.
const PSO_2: &str = "01ffffffffffffffffffffffffffffff";
const PSO_3: &str = "01eeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

/// What `left` holds, sorted, for comparing.
fn sorted(mut left: Vec<PathBuf>) -> Vec<PathBuf> {
    left.sort();
    left
}

/// The native folder's name is written out here, so that a change to how
/// it is put together cannot move every user's entries unseen.
#[test]
fn the_store_keeps_its_entries_in_the_native_folder_as_named_before() {
    let adapter = "a1".repeat(32);
    let plain = format!("blobs-windows-v1-{adapter}-000000000000000a-plain");
    assert_eq!(native_folder(A.adapter, A.driver, false), plain);
    assert_eq!(
        native_folder(A.adapter, A.driver, true),
        format!("blobs-windows-v1-{adapter}-000000000000000a-pix")
    );
    let scratch = Scratch::new();
    let store = disk(&scratch.0, A);
    let folder = scratch.0.join(plain);
    assert_eq!(store.entries.as_deref(), Some(folder.as_path()));
}

#[test]
fn only_this_adapters_older_drivers_folders_in_this_mode_are_deleted() {
    let scratch = Scratch::new();
    let root = &scratch.0;
    let current = folder_of(root, A, 10);
    let older = folder_of(root, WindowsIdentity { driver: 9, ..A }, 100);
    let oldest = folder_of(root, WindowsIdentity { driver: 1, ..A }, 1000);
    let newer = folder_of(root, WindowsIdentity { driver: 11, ..A }, 10);
    let other_adapter = folder_of(
        root,
        WindowsIdentity {
            adapter: [0xB2; 32],
            driver: 9,
            ..A
        },
        10,
    );
    let other_mode = folder_of(
        root,
        WindowsIdentity {
            driver: 9,
            pix: true,
            ..A
        },
        10,
    );
    let mut kept: Vec<PathBuf> =
        [&current, &newer, &other_adapter, &other_mode].into_iter().map(|dir| path_of(dir, PSO)).collect();
    // Names that only look like an older driver's folder, and the legacy folders.
    let (before, after) = native_folder_around_driver(A.adapter, A.pix);
    for name in [
        format!("{before}000000000000009{after}"),
        format!("{before}000000000000000g{after}"),
        format!("{before}000000000000000A{after}"),
        format!("{before}0000000000000009{after}-copy"),
        format!("x{before}0000000000000009{after}"),
        "blobs".to_owned(),
        "blobs-pix".to_owned(),
    ] {
        let entry = path_of(&root.join(name), PSO);
        put(&entry, &entry_file(10));
        kept.push(entry);
    }
    // A file under an older driver's folder name is not a folder of ours.
    let file = older_file(root);
    kept.push(file);

    let removed = remove_older_drivers(root, A);
    let bytes = 2 * HEADER as u64 + 1100;
    assert_eq!((removed.folders, removed.files, removed.bytes), (2, 2, bytes));
    assert_eq!(removed.left, Vec::<PathBuf>::new());
    assert!(!older.exists(), "an older driver's folder must be deleted");
    assert!(!oldest.exists(), "every older driver's folder must be deleted");
    for path in &kept {
        assert!(path.exists(), "{} must be kept", path.display());
    }
    let again = remove_older_drivers(root, A);
    assert_eq!((again.folders, again.files, again.left.len()), (0, 0, 0), "nothing is left to delete");
}

/// A file named as an older driver's folder of `A`'s.
fn older_file(root: &Path) -> PathBuf {
    let file = older(root, 2);
    fs::write(&file, entry_file(10)).unwrap();
    file
}

#[test]
fn a_pipelines_folder_that_cannot_be_read_deletes_nothing() {
    let scratch = Scratch::new();
    let removed = remove_older_drivers(&scratch.0.join("missing"), A);
    assert_eq!((removed.folders, removed.files, removed.left.len()), (0, 0, 0));
}

#[test]
fn the_stores_own_file_names_are_the_ones_its_writer_writes() {
    let entry = path_of(Path::new("folder"), PSO);
    let name = |path: &Path| path.file_name().unwrap().to_str().unwrap().to_owned();
    assert!(is_entry_file(&name(&entry)));
    assert!(is_entry_file(&name(&tmp_path(&entry))));
    let digits = &PSO[2..];
    for other in [
        digits.to_uppercase(),
        PSO[3..].to_owned(),
        PSO[1..].to_owned(),
        format!("{digits}.tmp"),
        format!("{digits}..tmp"),
        format!("{digits}.x.tmp"),
        format!("{digits}.12.tmp.bak"),
        format!("{digits}x"),
        format!("{}é", &digits[..29]),
    ] {
        assert!(!is_entry_file(&other), "{other} is not an entry's file");
    }
    assert!(is_index_file(INDEX_FILE));
    assert!(is_index_file("blobs-index-v1.4242.tmp"));
    for other in [
        "blobs-index-v2.txt",
        "blobs-index-v1.txt.bak",
        "blobs-index-v1.tmp",
        "blobs-index-v1..tmp",
        "blobs-index-v1.x.tmp",
        "Blobs-index-v1.txt",
    ] {
        assert!(!is_index_file(other), "{other} is not the names' index's");
    }
}

#[test]
fn an_entrys_file_begins_with_the_tag_and_its_blobs_length() {
    let whole = entry_file(10);
    let len = whole.len() as u64;
    let head = &whole[..OWN_HEAD];
    assert!(is_entry_bytes(head, len, true));
    assert!(!is_entry_bytes(head, len - 1, true), "a whole file shorter than its blob");
    assert!(!is_entry_bytes(head, len + 1, true), "a whole file longer than its blob");
    assert!(is_entry_bytes(head, len, false), "a temporary file written whole");
    assert!(is_entry_bytes(head, 16, false), "a temporary file cut short");
    assert!(!is_entry_bytes(head, len + 1, false), "a temporary file longer than its blob");
    assert!(!is_entry_bytes(&head[..15], len, true), "too short to tell");
    let mut other = head.to_vec();
    other[7] = b'2';
    assert!(!is_entry_bytes(&other, len, true), "another tag");
    let empty = entry_file(0);
    assert!(!is_entry_bytes(&empty[..OWN_HEAD], empty.len() as u64, true), "no blob");
}

#[test]
fn the_names_index_is_lines_of_names() {
    let line = format!("{PSO}\n");
    for text in [line.clone(), line.repeat(3), format!("{line}{PSO}"), format!("{line}0123")] {
        assert!(is_index_text(text.as_bytes()), "{text:?} is the names' index");
    }
    for text in [
        String::new(),
        "\n".to_owned(),
        format!("{}\n", PSO.to_uppercase()),
        format!("{PSO}\r\n"),
        format!("{}\n{line}", &PSO[..31]),
        format!("{PSO}0\n"),
        format!("{line}{PSO}0"),
        format!("{line}not hex"),
        format!("{line}\n"),
    ] {
        assert!(!is_index_text(text.as_bytes()), "{text:?} is not the names' index");
    }
}

#[test]
fn in_an_older_drivers_folder_the_stores_files_are_deleted_and_the_rest_left() {
    let scratch = Scratch::new();
    let root = &scratch.0;
    // All the store's: an entry and a temporary file cut short, an empty
    // two-digit folder, the warm manifest's files and the names' index's.
    let owned = folder_of(root, WindowsIdentity { driver: 1, ..A }, 10);
    let manifest = super::super::manifest::sample_file();
    let index = format!("{PSO}\n{PSO_2}\n");
    let owned_files: [(PathBuf, Vec<u8>); 5] = [
        (tmp_path(&path_of(&owned, PSO_2)), entry_file(10)[..37].to_vec()),
        (owned.join("warm-manifest-v1.bin"), manifest.clone()),
        (owned.join("warm-manifest-v1.4242.tmp"), manifest[..20].to_vec()),
        (owned.join(INDEX_FILE), index.clone().into_bytes()),
        (owned.join("blobs-index-v1.4242.tmp"), index.as_bytes()[..40].to_vec()),
    ];
    let mut bytes = HEADER as u64 + 10;
    for (path, contents) in &owned_files {
        put(path, contents);
        bytes += contents.len() as u64;
    }
    fs::create_dir_all(owned.join("ff")).unwrap();
    // The store's files beside what is not the store's.
    let mixed = folder_of(root, WindowsIdentity { driver: 2, ..A }, 10);
    put(&path_of(&mixed, "02ffffffffffffffffffffffffffffff"), &entry_file(20));
    let left = [
        mixed.join("notes.txt"),
        mixed.join("01").join("readme.txt"),
        mixed.join("zz").join(&PSO[2..]),
        mixed.join("AB").join(&PSO[2..]),
        // A file where a two-digit folder would be.
        mixed.join("cd"),
    ];
    for path in &left {
        put(path, &entry_file(10));
    }
    bytes += 2 * HEADER as u64 + 30;

    let removed = remove_older_drivers(root, WindowsIdentity { driver: 100, ..A });
    assert_eq!((removed.folders, removed.files, removed.bytes), (1, 8, bytes));
    assert!(!owned.exists(), "a folder of the store's files alone must be deleted");
    assert!(!path_of(&mixed, PSO).exists(), "the store's entry must be deleted beside what is not");
    assert!(!mixed.join("02").exists(), "an emptied two-digit folder must be deleted");
    let left_out = [left[0].clone(), left[1].clone(), mixed.join("zz"), mixed.join("AB"), left[4].clone()];
    assert_eq!(sorted(removed.left), sorted(left_out.to_vec()));
    for path in &left {
        assert_eq!(fs::read(path).unwrap(), entry_file(10), "{} must be left as it was", path.display());
    }
}

#[test]
fn files_named_as_the_stores_but_not_written_by_it_are_left() {
    let scratch = Scratch::new();
    let root = &scratch.0;
    let entry = format!("01/{}", &PSO[2..]);
    let entry_tmp = format!("01/{}.42.tmp", &PSO[2..]);
    let whole = entry_file(10);
    let foreign: [(&str, Vec<u8>); 15] = [
        (&entry, b"not the store's".to_vec()),
        (&entry, whole[..whole.len() - 1].to_vec()),
        (&entry, whole[..12].to_vec()),
        (&entry, Vec::new()),
        (&entry_tmp, b"partly written notes".to_vec()),
        (&entry_tmp, [&whole[..], b"more"].concat()),
        ("warm-manifest-v1.bin", b"VICMAN01 but short".to_vec()),
        ("warm-manifest-v1.bin", [&b"VICMAN02"[..], &[0; 32]].concat()),
        ("warm-manifest-v1.42.tmp", b"VICMA".to_vec()),
        (INDEX_FILE, Vec::new()),
        (INDEX_FILE, format!("{PSO}\nnot hex\n").into_bytes()),
        (INDEX_FILE, format!("{}\n", PSO.to_uppercase()).into_bytes()),
        (INDEX_FILE, format!("{PSO}\r\n").into_bytes()),
        (INDEX_FILE, format!("{}\n{PSO}\n", &PSO[..31]).into_bytes()),
        ("blobs-index-v1.42.tmp", format!("{PSO}0\n").into_bytes()),
    ];
    let mut left = Vec::new();
    for (driver, (name, contents)) in (1..).zip(foreign) {
        let path = older(root, driver).join(name);
        put(&path, &contents);
        left.push((path, contents));
    }

    let removed = remove_older_drivers(root, WindowsIdentity { driver: 100, ..A });
    assert_eq!((removed.folders, removed.files), (0, 0));
    assert_eq!(sorted(removed.left), sorted(left.iter().map(|(path, _)| path.clone()).collect()));
    for (path, contents) in &left {
        assert_eq!(&fs::read(path).unwrap(), contents, "{} must be left as it was", path.display());
    }
}

#[test]
fn what_changes_in_a_folder_after_it_is_listed_is_left() {
    let scratch = Scratch::new();
    let root = &scratch.0;
    let folder = folder_of(root, WindowsIdentity { driver: 1, ..A }, 10);
    let manifest = folder.join("warm-manifest-v1.bin");
    put(&manifest, &super::super::manifest::sample_file());
    put(&path_of(&folder, PSO_2), &entry_file(10));
    let dir = open_root(root).unwrap();
    let handle = open_dir_in(&dir, folder.file_name().unwrap()).unwrap();
    let listed = list(&handle).unwrap();
    let sub = open_dir_in(&handle, OsStr::new("01")).unwrap();
    let sub_listed = list(&sub).unwrap();

    // Since the listings: an entry and the manifest put over by what is
    // not the store's, an entry deleted, and an entry, a two-digit folder
    // of one and a file put there.
    fs::write(path_of(&folder, PSO), b"mine now").unwrap();
    fs::write(&manifest, b"mine now").unwrap();
    fs::remove_file(path_of(&folder, PSO_2)).unwrap();
    put(&path_of(&folder, PSO_3), &entry_file(10));
    let later = path_of(&folder, "02ffffffffffffffffffffffffffffff");
    put(&later, &entry_file(10));
    put(&folder.join("notes.txt"), b"mine");

    // The two-digit folder: what was the store's when listed is not now,
    // and the entry put there was not listed.
    let mut removed = Removed::default();
    assert!(!clear(&sub, &folder.join("01"), sub_listed, Level::Entries, &mut removed));
    drop(sub);
    assert_eq!((removed.files, removed.left), (0, vec![path_of(&folder, PSO)]));
    assert_eq!(fs::read(path_of(&folder, PSO_3)).unwrap(), entry_file(10));

    // The driver's folder: its two-digit folder is listed when it is
    // cleared, the rest when the driver's folder was.
    let mut removed = Removed::default();
    assert!(!clear(&handle, &folder, listed, Level::Driver, &mut removed));
    drop(handle);
    assert_eq!((removed.files, removed.bytes), (1, HEADER as u64 + 10), "the entry listed with its folder");
    assert!(!path_of(&folder, PSO_3).exists());
    assert_eq!(sorted(removed.left), sorted(vec![manifest.clone(), path_of(&folder, PSO)]));
    assert_eq!(fs::read(&manifest).unwrap(), b"mine now");
    assert_eq!(fs::read(path_of(&folder, PSO)).unwrap(), b"mine now");
    assert_eq!(fs::read(&later).unwrap(), entry_file(10), "a folder put there since must be left");
    assert_eq!(fs::read(folder.join("notes.txt")).unwrap(), b"mine");

    // All that was listed deleted, but a file put there since: the folder is left.
    let only = folder_of(root, WindowsIdentity { driver: 2, ..A }, 10);
    let handle = open_dir_in(&dir, only.file_name().unwrap()).unwrap();
    let sub = open_dir_in(&handle, OsStr::new("01")).unwrap();
    let sub_listed = list(&sub).unwrap();
    put(&path_of(&only, PSO_3), &entry_file(10));
    let mut removed = Removed::default();
    assert!(!clear(&sub, &only.join("01"), sub_listed, Level::Entries, &mut removed));
    drop(sub);
    assert_eq!((removed.files, removed.left), (1, vec![only.join("01")]));
    assert!(!path_of(&only, PSO).exists());
    assert_eq!(fs::read(path_of(&only, PSO_3)).unwrap(), entry_file(10));
}

#[test]
fn a_file_is_deleted_as_it_was_inspected_and_one_being_written_is_left() {
    let scratch = Scratch::new();
    let root = &scratch.0;
    let folder = folder_of(root, WindowsIdentity { driver: 1, ..A }, 10);
    put(&path_of(&folder, PSO_2), &entry_file(10));
    let dir = open_root(root).unwrap();
    let handle = open_dir_in(&dir, folder.file_name().unwrap()).unwrap();
    let sub = open_dir_in(&handle, OsStr::new("01")).unwrap();
    let entry = path_of(&folder, PSO);

    let (file, len) = inspect(&sub, OsStr::new(&PSO[2..]), Level::Entries).unwrap().expect("the store's entry");
    assert_eq!(len, HEADER as u64 + 10);
    // Until it is deleted, nothing else can change it.
    assert!(fs::write(&entry, b"mine").is_err(), "no other handle may write it");
    let other = folder.join("other");
    fs::write(&other, b"mine").unwrap();
    assert!(fs::rename(&other, &entry).is_err(), "nor put another file over it");
    assert!(fs::remove_file(&entry).is_err(), "nor delete it");
    mark_deleted(&file).unwrap();
    drop(file);
    assert!(!entry.exists());
    assert_eq!(fs::read(&other).unwrap(), b"mine");

    // A file another handle writes (an older install's run) is not opened.
    let writing = fs::OpenOptions::new().write(true).open(path_of(&folder, PSO_2)).unwrap();
    let refused = inspect(&sub, OsStr::new(&PSO_2[2..]), Level::Entries).map(|found| found.is_some());
    assert_eq!(refused.map_err(|error| error.raw_os_error()), Err(Some(32)), "a sharing violation");
    drop(writing);
    assert!(inspect(&sub, OsStr::new(&PSO_2[2..]), Level::Entries).unwrap().is_some());
}

/// Makes `link` a junction to the folder `target` (no privilege needed).
fn junction(link: &Path, target: &Path) {
    // mklink takes whole paths, without `..` or `/` in them.
    let made = std::process::Command::new("cmd")
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(std::path::absolute(link).unwrap())
        .arg(std::path::absolute(target).unwrap())
        .output()
        .unwrap();
    assert!(made.status.success(), "mklink /J: {}", String::from_utf8_lossy(&made.stdout));
}

#[test]
fn links_junctions_and_files_of_two_names_are_left_with_what_they_lead_to() {
    let scratch = Scratch::new();
    let root = scratch.0.join("pipelines");
    // The store's files outside the pipelines folder, that links lead to.
    let outside = scratch.0.join("outside");
    let target = outside.join(&PSO[2..]);
    put(&target, &entry_file(10));
    let elsewhere = folder_of(&scratch.0.join("elsewhere"), A, 10);

    let folder = older(&root, 1);
    // A junction named as a two-digit folder.
    fs::create_dir_all(&folder).unwrap();
    junction(&folder.join("01"), &outside);
    // A second name of the store's file, named as an entry.
    let second = path_of(&folder, "02ffffffffffffffffffffffffffffff");
    fs::create_dir_all(second.parent().unwrap()).unwrap();
    fs::hard_link(&target, &second).unwrap();
    // A link named as an entry (Windows lets an administrator, as on CI,
    // or Developer Mode make one).
    let link = path_of(&folder, "03ffffffffffffffffffffffffffffff");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    let linked = match std::os::windows::fs::symlink_file(&target, &link) {
        Ok(()) => true,
        Err(error) => {
            assert_eq!(error.raw_os_error(), Some(1314), "only for want of the privilege");
            false
        }
    };
    // An older driver's folder that is a junction to a folder of the store's files.
    junction(&older(&root, 2), &elsewhere);

    let removed = remove_older_drivers(&root, A);
    assert_eq!((removed.folders, removed.files), (0, 0));
    let mut left = vec![folder.join("01"), second.clone()];
    if linked {
        left.push(link.clone());
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    }
    assert_eq!(sorted(removed.left), sorted(left));
    assert!(fs::symlink_metadata(folder.join("01")).is_ok(), "the junction must be left");
    assert!(fs::symlink_metadata(older(&root, 2)).is_ok(), "the junction must be left");
    assert_eq!(fs::read(&target).unwrap(), entry_file(10));
    assert_eq!(fs::read(&second).unwrap(), entry_file(10));
    assert_eq!(fs::read(path_of(&elsewhere, PSO)).unwrap(), entry_file(10));
}
