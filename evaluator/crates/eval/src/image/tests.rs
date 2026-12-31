use std::path::{Path, PathBuf};

use native::cache::{Folder, Place, set_place};

use super::*;
use crate::testing::{Lock, vm_with};

/// Each form of code, with some errors that only a call finds.
const TEXT: &str = r#"
let
  inherit (builtins) map length;
  long = "a text that is longer than what fits in a symbol, so it is an object: ${toString (length [ 1 2 3 ])}";
  even = n: if n == 0 then true else odd (n - 1);
  odd = n: if n == 0 then false else even (n - 1);
  pattern = { a, b ? a + 1, c ? { inherit b; }, ... }@all: [ a b c.b (all.d or 7) (all ? d) ];
  numbers = { big = 123456789012; float = 1.5; small = 7; path = /a/b; text = "a text without an end, and no name"; };
  many = a: b: c: d: e: f: g: h: a + b * c - d / (e + f) + g + h;
  over = rec { x = 1; y = x + 1; __overrides = { x = 5; }; };
  name = "dynamic";
in
with numbers;
{
  result = [
    (even 11) (pattern { a = 1; }) (pattern { a = 1; d = 2; }) big float small path text long over.y
    (map (x: { ${name} = x; other.${name} = y: y + x; }) [ 1 2 ]) (many 1 2 3 4 5 6 7 8)
    ({ a = 1; } // { b = 2; }) ([ 1 ] ++ [ 2 ]) (1 < 2 && 2 <= 3 || !false) (rec { a.b = 1; c = a.b; })
    (assert length [ ] == 0; "good") (./file + "/more") (builtins ? currentTime) (__curPos.line) { } [ ]
  ];
  fails = { assertion = assert length [ 1 ] == 2; 1; missing = numbers.none; };
  unused = { a = x: { b, c }: with b; c + d; e = [ (y: z: y) ]; };
}
"#;

struct Files {
    folder: PathBuf,
}

impl Files {
    fn new(name: &str) -> Files {
        let folder = std::env::temp_dir().join(format!("nixeval-image-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).expect("a folder");
        Files { folder }
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.folder.join(name), text).expect("a file");
    }

    fn images(&self) -> PathBuf {
        self.folder.join("images")
    }

    fn image(&self) -> Vec<u32> {
        let file = std::fs::read_dir(self.images()).expect("a folder").next().expect("an image").expect("an entry");
        std::fs::read(file.path())
            .expect("an image")
            .as_chunks()
            .0
            .iter()
            .map(|word| u32::from_le_bytes(*word))
            .collect()
    }

    fn vm(&self, place: Option<Place>) -> (Lock, Vm) {
        let options = Options { check: CheckMode::Import, ..Options::default() };
        // The lock comes first.
        let (lock, vm) = vm_with(options.clone());
        drop(vm);
        set_place(place);
        let vm = Vm::new(options).expect("an evaluator");
        set_place(None);
        (lock, vm)
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

fn text_of(vm: &mut Vm, folder: &Path, file: &str) -> String {
    let path = folder.join(file);
    let text = format!("(import {}).result", path.display());
    let cell = vm.eval_text(text.as_bytes(), b"/");
    let mut out = Vec::new();
    let made = vm.forced(cell).and_then(|value| vm.deep(value).and_then(|_| vm.print(value, &mut out)));
    if made.is_err() {
        out = [b"error: ", vm.error.current.msg.as_bytes()].concat();
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The values of the files with a new evaluator, how many files were in its image, and how many of these were bad.
fn run(files: &Files, names: &[&str]) -> (Vec<String>, (u32, u32)) {
    let place = || Some(Place::Folder(Folder::new(files.images())));
    let (_lock, mut vm) = files.vm(place());
    set_place(place());
    let texts = names.iter().map(|name| text_of(&mut vm, &files.folder, name)).collect();
    vm.keep_image_if(|new, _| new != 0);
    set_place(None);
    (texts, vm.files_of_image())
}

#[test]
fn a_second_process_has_the_same_code() {
    let files = Files::new("same");
    files.write("a.nix", TEXT);
    files.write("b.nix", "{ result = (import ./a.nix).result ++ [ (x: x) ]; }");
    let (first, counts) = run(&files, &["a.nix"]);
    assert!(first[0].contains("good") && counts == (0, 0), "{first:?} {counts:?}");
    assert_eq!(run(&files, &["a.nix"]), (first.clone(), (1, 0)));
    // One file is new, then both are there.
    let (both, counts) = run(&files, &["b.nix", "a.nix"]);
    assert_eq!((&both[1], counts), (&first[0], (1, 0)));
    assert_eq!(run(&files, &["b.nix", "a.nix"]), (both.clone(), (2, 0)));
    // Code that nobody needed before comes to the code of its file.
    files.write("c.nix", "{ result = builtins.functionArgs ((import ./a.nix).unused.a 1); }");
    let (third, counts) = run(&files, &["c.nix"]);
    assert_eq!((&third[0][..], counts), ("{ b = false; c = false; }", (1, 0)));
    assert_eq!(run(&files, &["c.nix", "b.nix"]), (vec![third[0].clone(), both[0].clone()], (3, 0)));
}

#[test]
fn another_text_at_the_same_path_is_compiled() {
    let files = Files::new("text");
    files.write("a.nix", TEXT);
    run(&files, &["a.nix"]);
    files.write("a.nix", &TEXT.replace("\"good\"", "\"other\""));
    let (texts, counts) = run(&files, &["a.nix"]);
    assert!(texts[0].contains("other") && counts == (0, 0));
    files.write("a.nix", TEXT);
    assert_eq!(run(&files, &["a.nix"]).1, (1, 0));
}

#[test]
fn a_file_with_a_warning_is_not_in_the_image() {
    let files = Files::new("warning");
    files.write("a.nix", "let or = 1; f = x: x; in { result = builtins.length [ f or ]; }");
    for _ in 0..2 {
        assert_eq!(run(&files, &["a.nix"]), (vec!["1".to_string()], (0, 0)));
    }
}

#[test]
fn a_private_file_is_not_in_the_image() {
    use std::os::unix::fs::PermissionsExt;
    let files = Files::new("private");
    files.write("a.nix", "{ result = \"the secret of a private file\"; }");
    let allow = |mode| std::fs::set_permissions(files.folder.join("a.nix"), PermissionsExt::from_mode(mode)).unwrap();
    allow(0o600);
    run(&files, &["a.nix"]);
    assert_eq!(run(&files, &["a.nix"]).1, (0, 0));
    assert!(!String::from_utf8_lossy(bytes_of(&files.image())).contains("the secret"));
    allow(0o644);
    run(&files, &["a.nix"]);
    assert_eq!(run(&files, &["a.nix"]).1, (1, 0));
}

#[test]
fn an_old_image_gets_a_new_start() {
    let files = Files::new("old");
    files.write("a.nix", "{ result = \"a long text of a file that is gone\"; }");
    files.write("b.nix", "{ result = 1; }");
    run(&files, &["a.nix", "b.nix"]);
    std::fs::remove_file(files.folder.join("a.nix")).unwrap();
    let has_text = || String::from_utf8_lossy(bytes_of(&files.image())).contains("a file that is gone");
    for (day, stays) in [(today() - MOST_DAYS + 1, true), (today() + 1, false), (today() - MOST_DAYS, false)] {
        let file = std::fs::read_dir(files.images()).unwrap().next().unwrap().unwrap().path();
        let kept = std::fs::read(&file).unwrap();
        let mut image = files.image();
        image[6] = day;
        assert!(seal(&mut image));
        std::fs::write(&file, bytes_of(&image)).unwrap();
        assert_eq!(run(&files, &["b.nix"]).1, (1, 0));
        assert_eq!(has_text(), stays, "{day}");
        if !stays {
            assert_eq!(files.image()[6], today());
        }
        assert_eq!(run(&files, &["b.nix"]).1, (1, 0));
        std::fs::write(&file, kept).unwrap();
    }
}

fn value_with(files: &Files, image: &[u32]) -> (String, (u32, u32)) {
    let place = || Some(Place::Bytes(bytes_of(image).to_vec()));
    let (_lock, mut vm) = files.vm(place());
    set_place(place());
    let text = text_of(&mut vm, &files.folder, "a.nix");
    set_place(None);
    (text, vm.files_of_image())
}

#[test]
fn damage_costs_only_time() {
    let files = Files::new("damage");
    files.write("a.nix", TEXT);
    let (texts, _) = run(&files, &["a.nix"]);
    let image = files.image();
    assert_eq!(value_with(&files, &image), (texts[0].clone(), (1, 0)));
    let code = {
        let (_lock, vm) = files.vm(Some(Place::Bytes(bytes_of(&image).to_vec())));
        let keys = vm.images.image.as_ref().unwrap().keys;
        let path = files.folder.join("a.nix");
        keys.of_code(path.to_str().unwrap().as_bytes(), TEXT.as_bytes())
    };
    let entries = entries_of(&image).unwrap().step_by(ENTRY_WORDS).filter(|&at| whole(&image[at..]) != code);
    let names: Vec<Range<usize>> =
        entries.map(|at| image[at + 8] as usize..(image[at + 8] + image[at + 9]) as usize).collect();
    let step = image.len() / 200;
    for at in (0..image.len()).step_by(step) {
        let mut other = image.clone();
        other[at] ^= 1 << (at % 32);
        let (text, (loaded, _)) = value_with(&files, &other);
        // The tapes of names are not counted.
        let is_in_code = !names.iter().any(|tape| tape.contains(&at));
        assert_eq!((&text, loaded), (&texts[0], !is_in_code as u32), "word {at}");
        let (text, (loaded, _)) = value_with(&files, &image[..at]);
        assert_eq!((&text, loaded), (&texts[0], 0), "{at} words");
    }
    // A later version of the form, and an image of another evaluator.
    for at in [1, HEAD_WORDS - 1] {
        let mut other = image.clone();
        other[at] += 1;
        assert!(seal(&mut other));
        assert_eq!(value_with(&files, &other), (texts[0].clone(), (0, 0)));
    }
}

/// This number decides whether a value of a helper could have too many calls. If it is too high, the program starts again.
#[test]
fn the_code_of_another_file_does_not_count() {
    let files = Files::new("operators");
    files.write("a.nix", "{ result = 1 - (2 - (3 - (4 - 5))); }");
    files.write("b.nix", "{ result = 1 - 2; }");
    let operators = |names: &[&str]| {
        let place = || Some(Place::Folder(Folder::new(files.images())));
        let (_lock, mut vm) = files.vm(place());
        let before = vm.code.most_operators();
        set_place(place());
        names.iter().for_each(|name| drop(text_of(&mut vm, &files.folder, name)));
        vm.keep_image_if(|new, _| new != 0);
        set_place(None);
        (before, vm.code.most_operators(), vm.files_of_image().0)
    };
    let (start, most, _) = operators(&["a.nix", "b.nix"]);
    assert!(most > start + 1);
    assert_eq!(operators(&["b.nix"]), (start, start + 1, 1));
    assert_eq!(operators(&["a.nix"]), (start, most, 1));
}

/// The text of an error says which name came first. `made` gives the names of the files `x.nix` and `y.nix`, in this order.
fn write_names(files: &Files, made: [&[usize]; 2]) {
    let set = |names: &[usize]| {
        let names: String = names.iter().map(|i| format!("name{i} = {{ later{i} = x: x.other{i}; }}; ")).collect();
        format!("{{ {names} }}")
    };
    files.write("x.nix", &set(made[0]));
    files.write("y.nix", &set(made[1]));
    files.write(
        "order.nix",
        "let x = import ./x.nix; all = builtins.seq x (x // import ./y.nix); bad = builtins.mapAttrs (name: _: throw name) all; in { result = bad == bad // { }; }",
    );
}

/// The first name, how many lists of names came from an image, and how many did not.
fn first_name(files: &Files, place: impl Fn() -> Option<Place>, keeps: bool) -> (String, usize, usize) {
    let (_lock, mut vm) = files.vm(place());
    set_place(place());
    let text = text_of(&mut vm, &files.folder, "order.nix");
    let (loaded, new) = vm.lists_of_names();
    if keeps {
        vm.keep_image_if(|new, _| new != 0);
    }
    set_place(None);
    let name = text.strip_prefix("error: ").expect("an error").to_string();
    (name, loaded, new)
}

fn in_folder(files: &Files) -> impl Fn() -> Option<Place> {
    || Some(Place::Folder(Folder::new(files.images())))
}

#[test]
fn names_have_the_same_order_with_an_image() {
    let files = Files::new("names");
    let orders: [([&[usize]; 2], &str); 4] = [
        ([&[7, 3, 5], &[1, 2]], "name7"),
        ([&[3, 7, 5], &[1, 2]], "name3"),
        ([&[5, 3, 7], &[1, 5]], "name5"),
        ([&[7, 3, 5], &[1, 2]], "name7"),
    ];
    for (i, (made, first)) in orders.into_iter().enumerate() {
        write_names(&files, made);
        let (name, loaded, new) = first_name(&files, in_folder(&files), true);
        assert_eq!(name, first, "text {i}");
        // The last one has the texts of the first one.
        assert_eq!((loaded == 0, new == 0), (i < 3, i >= 3), "text {i}: {loaded} {new}");
        let (name, loaded, new) = first_name(&files, in_folder(&files), true);
        assert_eq!((&name[..], new), (first, 0), "text {i} again");
        assert!(loaded > 0);
        assert_eq!(first_name(&files, || None, false).0, first, "text {i} without an image");
    }
    // The same text at another place
    std::fs::create_dir(files.folder.join("moved")).unwrap();
    for name in ["x.nix", "y.nix", "order.nix"] {
        std::fs::rename(files.folder.join(name), files.folder.join("moved").join(name)).unwrap();
    }
    files.write("order.nix", "import ./moved/order.nix");
    let (name, loaded, new) = first_name(&files, in_folder(&files), false);
    assert_eq!((&name[..], loaded > 0, new), ("name7", true, 0));
}

#[test]
fn wrong_names_in_an_image_are_no_other_symbols() {
    let files = Files::new("names-wrong");
    write_names(&files, [&[7, 3, 5], &[1, 2]]);
    let (first, _, new) = first_name(&files, in_folder(&files), true);
    assert!(first == "name7" && new > 0);
    let image = files.image();
    let head = Head::of(image.first_chunk().unwrap()).unwrap();
    let key = head.keys.of_names(&std::fs::read(files.folder.join("x.nix")).unwrap());
    let entry =
        entries_of(&image).unwrap().step_by(ENTRY_WORDS).find(|&at| whole(&image[at..]) == key).expect("the names");
    let (at, size) = (image[entry + 8] as usize, image[entry + 9] as usize);
    assert!(size > 3);
    let with = |change: &dyn Fn(&mut [u32])| {
        let mut image = image.clone();
        change(&mut image);
        first_name(&files, || Some(Place::Bytes(bytes_of(&image).to_vec())), false)
    };
    let end = head.first + head.names.count;
    assert_eq!(with(&|_| {}), (first.clone(), new, 0));
    // Damage
    for word in at..at + size {
        let (name, loaded, _) = with(&|image| image[word] ^= 1);
        assert_eq!((name, loaded), (first.clone(), new - 1));
    }
    // A number that is no symbol, with right hashes
    for bad in [end, end + 1, u32::MAX] {
        let (name, loaded, _) = with(&|image| {
            image[at + size - 1] = bad;
            assert!(seal(image));
        });
        assert_eq!((name, loaded), (first.clone(), new - 1));
    }
    // The wrong names, and no names: only the order is another one.
    for change in [|names: &mut [u32]| names.reverse(), |names: &mut [u32]| names.fill(0)] {
        let (name, loaded, _) = with(&|image| {
            change(&mut image[at..at + size]);
            assert!(seal(image));
        });
        assert!(name.starts_with("name") && loaded == new, "{name}");
    }
}

#[test]
fn names_stay_when_a_full_image_starts_again() {
    let files = Files::new("names-full");
    write_names(&files, [&[7, 3, 5], &[1, 2]]);
    first_name(&files, in_folder(&files), true);
    files.write("other.nix", "1");
    let mut bytes = Vec::new();
    {
        let (_lock, mut vm) = files.vm(in_folder(&files)());
        set_place(in_folder(&files)());
        text_of(&mut vm, &files.folder, "other.nix");
        let image = vm.images.image.clone().unwrap();
        assert!(vm.write_only(&image, &vm.files_for_image(), &mut |part| bytes.extend_from_slice(part)));
        set_place(None);
    }
    let (name, loaded, new) = first_name(&files, || Some(Place::Bytes(bytes.clone())), false);
    assert_eq!((&name[..], loaded > 0, new), ("name7", true, 0));
}

#[test]
fn names_of_a_private_file_are_not_in_the_image() {
    use std::os::unix::fs::PermissionsExt;
    let files = Files::new("names-private");
    write_names(&files, [&[7, 3, 5], &[1, 2]]);
    std::fs::set_permissions(files.folder.join("x.nix"), PermissionsExt::from_mode(0o600)).unwrap();
    first_name(&files, in_folder(&files), true);
    let image = String::from_utf8_lossy(bytes_of(&files.image())).into_owned();
    assert!(!image.contains("name7") && image.contains("name1"));
    let (name, _, new) = first_name(&files, in_folder(&files), true);
    assert_eq!((&name[..], new), ("name7", 1));
}
