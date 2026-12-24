use std::fs;
use std::os::unix::fs::symlink;

use super::ahead;
use crate::eval::EvalConfig;
use crate::parallel;
use crate::sys;

#[test]
fn dump_writes_and_directory_reads_follow_demand() {
    let dir = tempfile::tempdir().unwrap();
    let dump = dir.path().join("dump");
    fs::create_dir(&dump).unwrap();
    symlink(&dump, dir.path().join("alias")).unwrap();
    let base = sys::path_to_internal(dir.path());
    let ev = EvalConfig::new().pure(false).dump_dir(dump.clone()).build();
    parallel::try_run(2, ev, move |ev| {
        let list = ev.eval_string(
            r#"[ (builtins.derivationStrict { name = "test-demand"; builder = "/bin/sh"; system = "test"; }).drvPath
                 (builtins.length (builtins.attrNames (builtins.readDir ./alias))) ]"#, &base
        ).unwrap();
        let cells = list.as_list().unwrap().cells();
        ahead(ev, 0..1, |i| &cells[i], None);
        assert_eq!(dump.read_dir().unwrap().count(), 0);
        ahead(ev, 1..2, |i| &cells[i], None);
        ev.force_cell(&cells[0]).unwrap();
        assert_eq!(ev.force_cell(&cells[1]).unwrap().as_int(), Some(1));
        assert_eq!(dump.read_dir().unwrap().count(), 1);
    }).unwrap();
}
