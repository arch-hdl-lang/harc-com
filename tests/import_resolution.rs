use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};
static ID: AtomicUsize = AtomicUsize::new(0);
struct Files(PathBuf);
impl Files {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "harc_import_{}_{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn write(&self, name: &str, text: &str) -> harc::ast::SourceFile {
        let p = self.0.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, text).unwrap();
        harc::parser::parse_source_named(p.display().to_string(), text).unwrap()
    }
}
impl Drop for Files {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[test]
fn missing_import_is_source_located_and_never_silent() {
    let f = Files::new();
    let entry = f.write("entry.harc", "use missing.Library\n");
    let err = harc::imports::resolve(&[entry]).unwrap_err();
    let text = format!("{err:?}");
    assert!(
        text.contains("unresolved import `missing.Library`"),
        "{text}"
    );
    assert!(text.contains("entry.harc:1:"), "{text}");
}
#[test]
fn transitive_imports_are_relative_to_the_importing_file() {
    let f = Files::new();
    let entry = f.write("entry.harc", "use nested.Library\n");
    f.write(
        "nested/Library.harc",
        "use Helper\nfunction lib()\nend function lib\n",
    );
    f.write(
        "nested/Helper.harc",
        "function helper()\nend function helper\n",
    );
    let imported = harc::imports::resolve(&[entry]).unwrap();
    assert_eq!(imported.len(), 2);
}
#[test]
fn each_explicit_input_uses_its_own_directory() {
    let f = Files::new();
    let a = f.write("a/entry.harc", "use LocalA\n");
    let b = f.write("b/entry.harc", "use LocalB\n");
    f.write("a/LocalA.harc", "function fa()\nend function fa\n");
    f.write("b/LocalB.harc", "function fb()\nend function fb\n");
    for inputs in [vec![a.clone(), b.clone()], vec![b, a]] {
        assert_eq!(harc::imports::resolve(&inputs).unwrap().len(), 2);
    }
}
#[test]
fn qualified_names_do_not_resolve_by_last_segment() {
    let f = Files::new();
    let entry = f.write(
        "entry.harc",
        "use wrong.Helper\nfunction Helper()\nend function Helper\n",
    );
    f.write("Helper.harc", "function helper()\nend function helper\n");
    assert!(harc::imports::resolve(&[entry]).is_err());
}
#[test]
fn repeated_imports_and_cycles_load_each_file_once() {
    let f = Files::new();
    let a = f.write("A.harc", "use B\nuse B\n");
    f.write("B.harc", "use A\n");
    assert_eq!(harc::imports::resolve(&[a]).unwrap().len(), 1);
}
#[test]
fn malformed_and_ambiguous_imports_are_errors() {
    let f = Files::new();
    let entry = f.write("entry.harc", "use Lib\n");
    fs::write(f.0.join("Lib.harc"), "function (").unwrap();
    assert!(format!(
        "{:?}",
        harc::imports::resolve(&[entry.clone()]).unwrap_err()
    )
    .contains("Lib.harc"));
    f.write("Lib.harc", "function lib()\nend function lib\n");
    f.write("Lib.arch", "bus Lib\nend bus Lib\n");
    assert!(
        format!("{:?}", harc::imports::resolve(&[entry]).unwrap_err()).contains("ambiguous import")
    );
}
#[test]
fn explicit_package_declarations_satisfy_qualified_imports() {
    let f = Files::new();
    let entry = f.write("entry.harc", "use P.f\n");
    let library = f.write(
        "lib.harc",
        "package P\nfunction f()\nend function f\nend package P\n",
    );
    assert!(harc::imports::resolve(&[entry, library])
        .unwrap()
        .is_empty());
}
#[test]
fn test_extension_imports_are_strict() {
    let f = Files::new();
    let entry = f.write(
        "entry.harc",
        "test T\nend test T\nextend T\nuse MissingLibrary\nend extend T\n",
    );
    let text = format!("{:?}", harc::imports::resolve(&[entry]).unwrap_err());
    assert!(text.contains("MissingLibrary"), "{text}");
    assert!(text.contains("entry.harc:4:"), "{text}");
}

#[test]
fn imported_names_cannot_hide_another_importers_file_or_missing_import() {
    let f = Files::new();
    let a = f.write("a/entry.harc", "use Local\n");
    let b = f.write("b/entry.harc", "use Local\n");
    f.write("a/Local.harc", "function Local()\nend function Local\n");
    f.write("b/Local.harc", "function Local()\nend function Local\n");
    for inputs in [vec![a.clone(), b.clone()], vec![b.clone(), a.clone()]] {
        assert_eq!(harc::imports::resolve(&inputs).unwrap().len(), 2);
    }
    fs::remove_file(f.0.join("b/Local.harc")).unwrap();
    for inputs in [vec![a.clone(), b.clone()], vec![b, a]] {
        let err = format!("{:?}", harc::imports::resolve(&inputs).unwrap_err());
        assert!(err.contains("unresolved import `Local`"), "{err}");
        assert!(err.contains("b/entry.harc:1:"), "{err}");
    }
}
