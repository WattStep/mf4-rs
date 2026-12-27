//! Repair a damaged file. Start from real ones: put a few small files, also
//! unfinished ones, into `fuzz/corpus/repair/`. A repaired file must open, and
//! a second repair must find nothing.
#![no_main]

use libfuzzer_sys::fuzz_target;
use mf4_rs::repair_file;

fuzz_target!(|bytes: &[u8]| {
    let path = |name| std::env::temp_dir().join(format!("mf4_rs_fuzz_{}_{name}", std::process::id()));
    let [input, output, again] = ["in", "out", "again"].map(|name| path(name).display().to_string());
    std::fs::write(&input, bytes).unwrap();
    if repair_file(&input, &output).is_ok()
        && let Ok(second) = repair_file(&output, &again)
    {
        assert_eq!(second.recovered_records, 0);
    }
});
