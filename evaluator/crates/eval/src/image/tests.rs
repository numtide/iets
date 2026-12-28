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
    let step = image.len() / 200;
    for at in (0..image.len()).step_by(step) {
        let mut other = image.clone();
        other[at] ^= 1 << (at % 32);
        let (text, (loaded, _)) = value_with(&files, &other);
        assert_eq!((&text, loaded), (&texts[0], 0), "word {at}");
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
