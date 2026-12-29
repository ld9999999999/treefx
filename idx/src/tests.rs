use crate::extract::*;
use crate::files::ListOpts;
use crate::lang::Lang;
use crate::pipeline::{self, NoControl, RunOpts};
use crate::{db, engine, enrich, query};
use std::path::PathBuf;

fn sc() -> query::Scope {
    query::Scope { tests: false, target: crate::plat::named("linux/amd64").unwrap() }
}

fn facts(lang: Lang, src: &str) -> Facts {
    Extractor::new().extract(lang, src.as_bytes()).expect("parse")
}

fn names(f: &Facts) -> Vec<(&str, u8)> {
    f.defs.iter().map(|d| (d.name.as_str(), d.kind)).collect()
}

#[test]
fn odin_defs_refs_and_allocs() {
    let f = facts(
        Lang::Odin,
        "package a\nimport \"core:fmt\"\nVec :: struct { x: int }\nhelper :: proc() {}\nmain :: proc() {\n  helper()\n  p := new(Vec)\n  fmt.println(p)\n}\n",
    );
    let n = names(&f);
    assert!(n.contains(&("Vec", D_TYPE)) && n.contains(&("helper", D_FUNC)) && n.contains(&("main", D_FUNC)), "{n:?}");
    assert!(f.refs.iter().any(|r| r.name == "helper" && r.kind == R_CALL && r.line == 6));
    assert!(f.refs.iter().any(|r| r.name == "Vec" && r.kind == R_NEW), "new(Vec) is an allocation");
    assert!(f.refs.iter().any(|r| r.name == "println" && r.qual.as_deref() == Some("fmt")));
    let main_idx = f.defs.iter().position(|d| d.name == "main").unwrap() as i32;
    assert!(f.refs.iter().filter(|r| r.name == "helper").all(|r| r.def == main_idx), "calls belong to the enclosing proc");
}

#[test]
fn c_static_flag_and_calls() {
    let f = facts(Lang::C, "static int helper(int a) { return a; }\nint run(void) { return helper(1); }\n");
    let h = f.defs.iter().find(|d| d.name == "helper").unwrap();
    assert_eq!(h.flags & F_STATIC, F_STATIC);
    assert_eq!(f.defs.iter().find(|d| d.name == "run").unwrap().flags & F_STATIC, 0);
    assert!(f.refs.iter().any(|r| r.name == "helper" && r.kind == R_CALL));
}

#[test]
fn csharp_and_rust_basics() {
    let f = facts(Lang::CSharp, "class A { void M() { N(); new B(); } void N() {} }\nclass B {}\n");
    assert!(names(&f).contains(&("M", D_FUNC)));
    assert!(f.refs.iter().any(|r| r.name == "N" && r.kind == R_CALL));
    assert!(f.refs.iter().any(|r| r.name == "B" && r.kind == R_NEW));
    let f = facts(Lang::Rust, "struct S;\nfn a() { b(); }\nfn b() {}\n");
    assert!(names(&f).contains(&("S", D_TYPE)) && names(&f).contains(&("a", D_FUNC)));
    assert!(f.refs.iter().any(|r| r.name == "b" && r.kind == R_CALL));
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("tfx-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn write(root: &PathBuf, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

fn index(root: &PathBuf) -> PathBuf {
    let dbp = root.join(".tfx.db");
    pipeline::scan(root, &dbp, &ListOpts { submodules: vec![], all_submodules: false, excludes: vec![".tfx.db*".into()], max_file_bytes: 1 << 20 }).unwrap();
    let opts = RunOpts { workers: 2, max_file_bytes: 1 << 20, budget_bytes: 1 << 20, quiet: true };
    pipeline::run_pending(root, &dbp, &opts, &NoControl).unwrap();
    dbp
}

#[test]
fn odin_packages_are_directories() {
    let root = tmp("odin");
    write(&root, "a/one.odin", "package a\nhelper :: proc() {}\nuse_it :: proc() { helper() }\n");
    // Same name in another package: a bare call in package a must not reach it.
    write(&root, "b/two.odin", "package b\nhelper :: proc() {}\n");
    write(&root, "c/three.odin", "package c\nimport b \"../b\"\ngo :: proc() { b.helper() }\n");
    let dbp = index(&root);
    let c = db::open_ro(&dbp).unwrap();
    let a_helper = query::resolve_target(&c, "a/one.odin:2", &sc()).unwrap();
    let b_helper = query::resolve_target(&c, "b/two.odin:2", &sc()).unwrap();
    let callers_a = query::referrers(&c, &[a_helper], &[R_CALL], 10, &sc()).unwrap();
    assert_eq!(callers_a.iter().map(|h| h.symbol.clone().unwrap()).collect::<Vec<_>>(), vec!["use_it"]);
    let callers_b = query::referrers(&c, &[b_helper], &[R_CALL], 10, &sc()).unwrap();
    assert_eq!(callers_b.iter().map(|h| h.symbol.clone().unwrap()).collect::<Vec<_>>(), vec!["go"], "pkg.name resolves through the import");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn c_static_functions_stay_in_their_file() {
    let root = tmp("c");
    write(&root, "x.c", "static void put(void) {}\nvoid a(void) { put(); }\n");
    write(&root, "y.c", "void put(void) {}\nvoid b(void) { put(); }\n");
    let dbp = index(&root);
    let c = db::open_ro(&dbp).unwrap();
    let sx = query::resolve_target(&c, "x.c:1", &sc()).unwrap();
    let hits = query::referrers(&c, &[sx], &[R_CALL], 10, &sc()).unwrap();
    assert_eq!(hits.iter().map(|h| h.symbol.clone().unwrap()).collect::<Vec<_>>(), vec!["a"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn rescan_marks_changed_files_pending_and_reindex_replaces_facts() {
    let root = tmp("rescan");
    write(&root, "a.odin", "package a\nold_name :: proc() {}\n");
    let dbp = index(&root);
    {
        let c = db::open_ro(&dbp).unwrap();
        assert_eq!(db::count_pending(&c).unwrap(), 0);
    }
    std::thread::sleep(std::time::Duration::from_millis(1100)); // mtime has 1 s resolution
    write(&root, "a.odin", "package a\nnew_name :: proc() {}\nextra :: proc() {}\n");
    write(&root, "gone.odin", "package a\n");
    let r = pipeline::scan(&root, &dbp, &ListOpts { submodules: vec![], all_submodules: false, excludes: vec![".tfx.db*".into()], max_file_bytes: 1 << 20 }).unwrap().0;
    assert_eq!((r.added, r.changed, r.removed), (1, 1, 0));
    // While pending, the old facts still answer queries.
    assert!(query::search(&db::open_ro(&dbp).unwrap(), "old_name", None, 5, &sc()).unwrap().len() == 1);
    let opts = RunOpts { workers: 1, max_file_bytes: 1 << 20, budget_bytes: 1 << 20, quiet: true };
    pipeline::run_pending(&root, &dbp, &opts, &NoControl).unwrap();
    let c = db::open_ro(&dbp).unwrap();
    assert!(query::search(&c, "old_name", None, 5, &sc()).unwrap().is_empty());
    assert_eq!(query::search(&c, "new_name", None, 5, &sc()).unwrap().len(), 1);
    assert_eq!(db::count_pending(&c).unwrap(), 0);
    std::fs::remove_file(root.join("gone.odin")).unwrap();
    let r = pipeline::scan(&root, &dbp, &ListOpts { submodules: vec![], all_submodules: false, excludes: vec![".tfx.db*".into()], max_file_bytes: 1 << 20 }).unwrap().0;
    assert_eq!(r.removed, 1);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn rust_and_csharp_implementations() {
    let f = facts(
        Lang::Rust,
        "trait T {}\nstruct S;\nimpl T for S {}\nimpl<X> a::T for Foo<X> {}\nimpl S {}\n",
    );
    let impls: Vec<_> = f.defs.iter().filter(|d| d.kind == D_IMPL).map(|d| d.name.as_str()).collect();
    assert_eq!(impls, vec!["S", "Foo", "S"], "one impl def per block, no duplicates");
    let ir: Vec<_> = f.refs.iter().filter(|r| r.kind == R_IMPL).collect();
    assert_eq!(ir.len(), 2);
    assert!(ir.iter().all(|r| r.name == "T"));
    // The implementer is the impl block, not whatever precedes it.
    assert_eq!(f.defs[ir[0].def as usize].kind, D_IMPL);

    let f = facts(Lang::CSharp, "interface I {}\nclass B {}\nclass A<T> : B, I, N.J<T> { }\n");
    let bases: Vec<_> = f.refs.iter().filter(|r| r.kind == R_IMPL).map(|r| r.name.as_str()).collect();
    assert_eq!(bases, vec!["B", "I", "J"]);
    assert_eq!(f.defs.iter().filter(|d| d.name == "A").count(), 1);
    assert!(f.refs.iter().filter(|r| r.kind == R_IMPL).all(|r| f.defs[r.def as usize].name == "A"));
}

#[test]
fn implementations_query() {
    let root = tmp("impls");
    write(&root, "t.rs", "pub trait Shape { fn area(&self); }\npub struct Sq;\nimpl Shape for Sq { fn area(&self) {} }\n");
    write(&root, "u.rs", "struct Circle;\nimpl crate::Shape for Circle { fn area(&self) {} }\nimpl std::fmt::Display for Circle {}\n");
    write(&root, "x.cs", "interface IFoo {}\nclass Impl1 : IFoo {}\nclass Impl2 : Impl1, IFoo {}\n");
    let dbp = index(&root);
    let c = db::open_ro(&dbp).unwrap();
    let shape = query::resolve_target(&c, "t.rs:1", &sc()).unwrap();
    let v = query::implementations(&c, &[shape], 10, &sc()).unwrap();
    let names: Vec<_> = v.iter().map(|d| (d.name.as_str(), d.kind.as_str())).collect();
    assert_eq!(names, vec![("Sq", "type"), ("Circle", "type")], "{names:?}");
    let ifoo = query::resolve_target(&c, "x.cs:1", &sc()).unwrap();
    let v = query::implementations(&c, &[ifoo], 10, &sc()).unwrap();
    assert_eq!(v.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), vec!["Impl1", "Impl2"]);
    // Usages of a type do not include its implementers.
    let sq = query::resolve_target(&c, "t.rs:2", &sc()).unwrap();
    assert!(query::implementations(&c, &[sq], 10, &sc()).unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn extraction_version_change_makes_files_pending() {
    let root = tmp("ver");
    write(&root, "a.odin", "package a\nf :: proc() {}\n");
    let dbp = index(&root);
    let c = db::open_rw(&dbp).unwrap();
    db::set_meta(&c, "extract_version", "0").unwrap();
    drop(c);
    let r = pipeline::scan(&root, &dbp, &ListOpts { submodules: vec![], all_submodules: false, excludes: vec![".tfx.db*".into()], max_file_bytes: 1 << 20 }).unwrap().0;
    assert_eq!(r.pending, 1);
    let _ = std::fs::remove_dir_all(&root);
}

// ---- platforms ---------------------------------------------------------------

#[test]
fn platform_sets() {
    use crate::plat::*;
    let linux = named("linux").unwrap();
    let win = named("windows").unwrap();
    assert!(!intersects(linux, win));
    assert!(intersects(linux, ALL));
    assert_eq!(from_file_name("a/event_linux.odin"), linux);
    assert_eq!(from_file_name("a/event_windows_arm64.odin"), win & named("arm64").unwrap());
    assert_eq!(from_file_name("a/x_amd64.odin"), named("amd64").unwrap());
    assert_eq!(from_file_name("a/linux.odin"), ALL, "a bare name is not a suffix");
    assert_eq!(from_file_name("a/event_test.odin"), ALL);
    // `#+build` lines: comma = or, space = and, ! = not; lines combine with and.
    let t = from_build_tags(b"#+build linux, darwin\n#+build !darwin\npackage a\n");
    assert_eq!(t, linux);
    let t = from_build_tags(b"#+build !windows\npackage a\n");
    assert!(intersects(t, linux) && !intersects(t, win));
    let t = from_build_tags(b"#+build linux amd64\npackage a\n");
    assert!(intersects(t, named("linux/amd64").unwrap()) && !intersects(t, named("linux/arm64").unwrap()));
    assert_eq!(from_build_tags(b"package a\n#+build windows\n"), ALL, "tags after `package` do not count");
    assert_eq!(describe(linux | named("darwin").unwrap()).as_deref(), Some("linux,darwin"));
    assert_eq!(describe(ALL), None);
}

#[test]
fn odin_when_blocks_restrict_definitions() {
    use crate::plat::*;
    let f = facts(
        Lang::Odin,
        "#+build !js\npackage a\nwhen ODIN_OS == .Windows {\n f1 :: proc() {}\n} else when ODIN_OS == .Linux || ODIN_OS == .Darwin {\n f2 :: proc() {}\n} else {\n f3 :: proc() {}\n}\nplain :: proc() {}\n",
    );
    let plat = |n: &str| f.defs.iter().find(|d| d.name == n).unwrap().plat;
    let (win, linux, darwin) = (named("windows").unwrap(), named("linux").unwrap(), named("darwin").unwrap());
    assert!(intersects(plat("f1"), win) && !intersects(plat("f1"), linux));
    assert!(intersects(plat("f2"), linux) && intersects(plat("f2"), darwin) && !intersects(plat("f2"), win));
    assert!(!intersects(plat("f3"), win) && !intersects(plat("f3"), linux) && intersects(plat("f3"), named("freebsd").unwrap()));
    assert_eq!(plat("plain"), ALL);
    assert!(!intersects(f.plat, named("js").unwrap()), "file-level #+build is kept on the facts");
}

#[test]
fn platform_variants_resolve_by_platform() {
    let root = tmp("plat");
    write(&root, "ev/event_linux.odin", "package ev\nupdate :: proc() {}\n");
    write(&root, "ev/event_windows.odin", "package ev\nupdate :: proc() {}\n");
    write(&root, "ev/generic.odin", "package ev\nrun :: proc() { update() }\n");
    write(&root, "ev/win_only_windows.odin", "package ev\nwin_run :: proc() { update() }\n");
    let dbp = index(&root);
    let c = db::open_ro(&dbp).unwrap();
    let lin = query::resolve_target(&c, "ev/event_linux.odin:2", &sc()).unwrap();
    let win = query::resolve_target(&c, "ev/event_windows.odin:2", &sc()).unwrap();
    // As linux: generic code calls the linux variant, the windows file its own.
    let from_linux = query::referrers(&c, &[lin.clone()], &[R_CALL], 10, &sc()).unwrap();
    assert_eq!(from_linux.iter().map(|h| h.symbol.clone().unwrap()).collect::<Vec<_>>(), vec!["run"]);
    assert!(!from_linux[0].ambiguous, "no longer ambiguous");
    let from_win = query::referrers(&c, &[win.clone()], &[R_CALL], 10, &sc()).unwrap();
    assert_eq!(from_win.iter().map(|h| h.symbol.clone().unwrap()).collect::<Vec<_>>(), vec!["win_run"]);
    // Read as windows, generic code calls the windows variant instead.
    let as_win = query::Scope { tests: false, target: crate::plat::named("windows").unwrap() };
    let v = query::referrers(&c, &[win], &[R_CALL], 10, &as_win).unwrap();
    assert_eq!(v.iter().map(|h| h.symbol.clone().unwrap()).collect::<Vec<_>>(), vec!["run", "win_run"]);
    let _ = std::fs::remove_dir_all(&root);
}

// ---- tests are skipped unless asked for --------------------------------------------

#[test]
fn test_paths() {
    let t = |l: Lang, p: &str| l.is_test_path(p);
    assert!(t(Lang::Odin, "cmd/hook/hook_test.odin") && t(Lang::Odin, "tests/a.odin"));
    assert!(!t(Lang::Odin, "cmd/hook/hook.odin") && !t(Lang::Odin, "latest/a.odin"));
    assert!(t(Lang::Rust, "rustls/src/client/test.rs") && t(Lang::Rust, "rustls/tests/api.rs") && t(Lang::Rust, "rustls-test/src/lib.rs"));
    assert!(t(Lang::Rust, "a/benches/b.rs") && !t(Lang::Rust, "a/src/contest.rs"));
    assert!(t(Lang::CSharp, "Foo.Tests/Bar.cs") && t(Lang::CSharp, "src/BarTests.cs") && t(Lang::CSharp, "src/BarTest.cs"));
    assert!(!t(Lang::CSharp, "src/Latest.cs") && !t(Lang::CSharp, "src/Protest.cs"));
    assert!(t(Lang::C, "tools/testing/selftests/x.c") && t(Lang::C, "lib/test_bitmap.c") && t(Lang::C, "lib/kunit/a.c"));
    assert!(t(Lang::C, "drivers/x/foo_kunit.c") && !t(Lang::C, "drivers/x/foo.c"));
}

#[test]
fn test_definitions_are_flagged_from_attributes() {
    let f = facts(Lang::Odin, "package a\n@(test)\nt1 :: proc() { helper() }\nhelper :: proc() {}\n");
    assert_eq!(f.defs.iter().find(|d| d.name == "t1").unwrap().flags & F_TEST, F_TEST);
    assert_eq!(f.defs.iter().find(|d| d.name == "helper").unwrap().flags & F_TEST, 0);
    let f = facts(
        Lang::Rust,
        "fn real() {}\n#[cfg(test)]\nmod tests {\n    fn helper() {}\n    #[test]\n    fn t() { helper(); }\n}\n#[cfg(not(test))]\nfn prod() {}\n#[cfg_attr(test, derive(Debug))]\nstruct S;\n#[tokio::test]\nasync fn a() {}\n",
    );
    let fl = |n: &str| f.defs.iter().find(|d| d.name == n).unwrap().flags & F_TEST != 0;
    assert!(fl("tests") && fl("helper") && fl("t") && fl("a"), "module, its children, and attribute tests");
    assert!(!fl("real") && !fl("prod") && !fl("S"), "cfg(not(test)) and cfg_attr are not tests");
    let f = facts(Lang::CSharp, "class A { [Fact] public void T() {} [Obsolete] public void M() {} }\n[TestFixture]\nclass B { void X() {} }\n");
    let fl = |n: &str| f.defs.iter().find(|d| d.name == n).unwrap().flags & F_TEST != 0;
    assert!(fl("T") && fl("B") && fl("X") && !fl("M") && !fl("A"));
}

#[test]
fn queries_skip_tests_unless_asked() {
    let root = tmp("skiptests");
    write(&root, "a/work.odin", "package a\nwork :: proc() {}\nuse_work :: proc() { work() }\n");
    // A test-only helper that shares a name with real code, plus a test calling the real one.
    write(&root, "a/work_test.odin", "package a\n@(test)\nit_works :: proc() { work() }\nsetup :: proc() {}\n");
    write(&root, "b/other.odin", "package b\nsetup :: proc() {}\n");
    let dbp = index(&root);
    let c = db::open_ro(&dbp).unwrap();
    let with = query::Scope { tests: true, ..sc() };
    // search
    let names = |v: Vec<query::DefRow>| v.into_iter().map(|d| d.path).collect::<Vec<_>>();
    assert_eq!(names(query::search(&c, "setup", None, 10, &sc()).unwrap()), vec!["b/other.odin"]);
    assert_eq!(names(query::search(&c, "setup", None, 10, &with).unwrap()).len(), 2);
    // callers
    let work = query::resolve_target(&c, "a/work.odin:2", &sc()).unwrap();
    let callers = |s: &query::Scope| {
        query::referrers(&c, &[work.clone()], &[R_CALL], 10, s).unwrap().into_iter().map(|h| h.symbol.unwrap()).collect::<Vec<_>>()
    };
    assert_eq!(callers(&sc()), vec!["use_work"]);
    assert_eq!(callers(&with), vec!["use_work", "it_works"]);
    // asking about a test itself shows its calls without needing the flag
    let t = query::resolve_target(&c, "a/work_test.odin:3", &sc()).unwrap();
    assert!(t.is_test());
    assert_eq!(query::callees(&c, &t, 10, &sc()).unwrap().len(), 1);
    // a name that only tests define still resolves
    write(&root, "a/only_test.odin", "package a\nonly_in_tests :: proc() {}\n");
    let dbp = index(&root);
    let c = db::open_ro(&dbp).unwrap();
    assert_eq!(query::resolve_target(&c, "only_in_tests", &sc()).unwrap().name, "only_in_tests");
    let _ = std::fs::remove_dir_all(&root);
}

// ---- C#: namespaces, usings, receiver types, overloads ------------------------------

fn callers_of(c: &rusqlite::Connection, at: &str) -> Vec<String> {
    let t = query::resolve_target(c, at, &sc()).unwrap();
    let mut v: Vec<String> = query::referrers(c, &[t], &[R_CALL, R_NEW, R_FN], 50, &sc())
        .unwrap()
        .iter()
        .map(|h| format!("{}:{}{}", h.site_path, h.symbol.clone().unwrap_or_default(), if h.ambiguous { "?" } else { "" }))
        .collect();
    v.sort();
    v
}

#[test]
fn csharp_facts_carry_namespaces_arity_and_receiver_types() {
    let f = facts(
        Lang::CSharp,
        "using static A.Util;\nusing J = N.Json;\nglobal using System.Text;\nnamespace A.B;\nclass Foo {\n  Bar _bar;\n  void M(int a, string b = \"\", params int[] r) { _bar.Run(1); var z = new Zed(); z.Do(); this.Own(); }\n  static void E(this Foo f, int x) { }\n}\n",
    );
    let foo = f.defs.iter().find(|d| d.name == "Foo").unwrap();
    assert_eq!(foo.ns.as_deref(), Some("A.B"));
    let m = f.defs.iter().find(|d| d.name == "M").unwrap();
    assert_eq!(m.arity, 1 | (255 << 8), "one required, any number up to params");
    let e = f.defs.iter().find(|d| d.name == "E").unwrap();
    assert!(e.flags & crate::extract::F_EXT != 0);
    let q = |n: &str| f.refs.iter().find(|r| r.name == n).and_then(|r| r.qual.clone());
    assert_eq!(q("Run").as_deref(), Some(":Bar"), "field type");
    assert_eq!(q("Do").as_deref(), Some(":Zed"), "var from new");
    assert_eq!(q("Own").as_deref(), Some("this"));
    let kinds: Vec<(u8, &str)> = f.imports.iter().map(|i| (i.kind, i.path.as_str())).collect();
    assert_eq!(kinds, vec![(1, "A.Util"), (2, "N.Json"), (4, "System.Text")]);
    assert_eq!(f.imports[1].alias.as_deref(), Some("J"));
}

#[test]
fn csharp_binding_uses_namespaces_receivers_and_arity() {
    let root = tmp("cs");
    // Two classes with the same method name, in different namespaces.
    write(&root, "a/Log.cs", "namespace Acme.A;\npublic class Log {\n public void Write(string s) { }\n}\n");
    write(&root, "b/Log.cs", "namespace Acme.B;\npublic class Log {\n public void Write(string s) { }\n}\n");
    // Overloads by argument count.
    write(&root, "c/Sink.cs", "namespace Acme.C;\npublic class Sink {\n public void Put(int a) { }\n public void Put(int a, int b) { }\n}\n");
    // Inheritance and `this`/`base`.
    write(&root, "d/Animal.cs", "namespace Acme.D;\npublic class Animal {\n public virtual void Speak() { }\n}\npublic class Dog : Animal {\n public override void Speak() { base.Speak(); }\n public void Go() { Speak(); this.Speak(); }\n}\n");
    // Extension method.
    write(&root, "e/Ext.cs", "namespace Acme.E;\npublic static class Ext {\n public static void Shout(this Animal a) { }\n}\n");
    // Users.
    write(&root, "u/UsesA.cs", "using Acme.A;\nnamespace App;\nclass UsesA { void Go() { var l = new Log(); l.Write(\"x\"); } }\n");
    write(&root, "u/UsesB.cs", "namespace App;\nusing Acme.B;\nclass UsesB { Log _log; void Go() { _log.Write(\"y\"); } }\n");
    write(&root, "u/UsesAlias.cs", "using L = Acme.A.Log;\nnamespace App;\nclass UsesAlias { void Go() { L.Write(\"z\"); } }\n");
    write(&root, "u/UsesSink.cs", "using Acme.C;\nnamespace App;\nclass UsesSink { void One(Sink s) { s.Put(1); } void Two(Sink s) { s.Put(1, 2); } }\n");
    write(&root, "u/UsesExt.cs", "using Acme.D;\nusing Acme.E;\nnamespace App;\nclass UsesExt { void Go(Animal a) { a.Shout(); a.Speak(); } }\n");
    let dbp = index(&root);
    let c = db::open_ro(&dbp).unwrap();

    // Same name in two namespaces: each caller binds to the namespace it uses.
    assert_eq!(callers_of(&c, "a/Log.cs:3"), vec!["u/UsesA.cs:Go", "u/UsesAlias.cs:Go"]);
    assert_eq!(callers_of(&c, "b/Log.cs:3"), vec!["u/UsesB.cs:Go"]);
    // Overloads: one argument picks the first, two the second.
    assert_eq!(callers_of(&c, "c/Sink.cs:3"), vec!["u/UsesSink.cs:One"]);
    assert_eq!(callers_of(&c, "c/Sink.cs:4"), vec!["u/UsesSink.cs:Two"]);
    // `base.Speak()` is the base class; `Speak()` and `this.Speak()` are the override.
    assert_eq!(callers_of(&c, "d/Animal.cs:3"), vec!["d/Animal.cs:Speak", "u/UsesExt.cs:Go"]);
    assert_eq!(callers_of(&c, "d/Animal.cs:6"), vec!["d/Animal.cs:Go", "d/Animal.cs:Go"]);
    // Extension method called as a method.
    assert_eq!(callers_of(&c, "e/Ext.cs:3"), vec!["u/UsesExt.cs:Go"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn csharp_call_chains_follow_declared_member_types() {
    let f = facts(
        Lang::CSharp,
        "class Svc : Base {\n Repo repo;\n Repo Repo2 { get; set; }\n async Task Run(Repo r) {\n r.Db.Save();\n repo.Db.Find(1).Touch();\n _repo.Db.Save();\n (await r.OpenAsync()).Save();\n r?.Db?.Save();\n r.Get<Db>().Save();\n Config.Instance.Load();\n System.IO.File.Exists(\"x\");\n }\n}\nclass Repo { Db Db { get; } Task<Db> OpenAsync() => null; T Get<T>() => default; }\n",
    );
    let q = |line: u32, n: &str| f.refs.iter().find(|r| r.name == n && r.line == line).and_then(|r| r.qual.clone());
    assert_eq!(q(5, "Save").as_deref(), Some("~Repo|Db"));
    assert_eq!(q(6, "Find").as_deref(), Some("~Repo|Db"));
    assert_eq!(q(6, "Touch").as_deref(), Some("~Repo|Db|Find"));
    assert_eq!(q(7, "Save").as_deref(), Some("~Svc|_repo|Db"), "a field of a base type is followed from this type");
    assert_eq!(q(8, "Save").as_deref(), Some("~Repo|OpenAsync"));
    assert_eq!(q(9, "Save").as_deref(), Some("~Repo|Db"), "?. reads like .");
    assert_eq!(q(10, "Save").as_deref(), Some("~Repo|Get"), "type arguments are not part of the name");
    assert_eq!(q(11, "Load").as_deref(), Some("~=Config|Instance"), "a written-out type keeps its text as fallback");
    assert_eq!(q(12, "Exists").as_deref(), Some("System.IO.File"), "namespaces stay dotted text");
    let m = |o: &str, n: &str| f.members.iter().find(|m| m.owner == o && m.name == n).map(|m| m.ty.clone());
    assert_eq!(m("Svc", "Repo2").as_deref(), Some("Repo"));
    assert_eq!(m("Repo", "OpenAsync").as_deref(), Some("Db"), "Task<T> gives T");
    assert_eq!(m("Repo", "Get"), None, "a type parameter names no type");
}

#[test]
fn csharp_binding_follows_call_chains() {
    let root = tmp("cschain");
    write(&root, "a/Db.cs", "namespace A;\npublic class Db {\n public void Save() { }\n public Row Find(int i) => null;\n}\npublic class Row {\n public void Touch() { }\n}\n");
    // Another class has the same method names, so only the types can tell them apart.
    write(&root, "b/Other.cs", "namespace B;\npublic class Cache {\n public void Save() { }\n}\npublic class Cell {\n public void Touch() { }\n}\n");
    write(&root, "a/Repo.cs", "namespace A;\npublic class Repo {\n public Db Db { get; }\n public Task<Db> OpenAsync() => null;\n}\npublic class Base {\n protected Repo _repo;\n}\n");
    // A `using` alias names the type: `Cfg.Db` is `A.Db`, and a library type ends the chain.
    write(&root, "u/Alias.cs", "using Repo2 = A.Repo;\nnamespace App;\nclass Alias { Repo2 r; void M() { r.Db.Save(); r.Db.ToString(); var s = \"x\"; s.Trim().Save(); } }\n");
    write(&root, "u/Use.cs", "using A;\nusing B;\nnamespace App;\nclass Use : Base {\n Cache cache;\n void P(Repo r) { r.Db.Save(); }\n void Q(Repo r) { r.Db.Find(1).Touch(); }\n void R() { _repo.Db.Save(); }\n async Task S(Repo r) { (await r.OpenAsync()).Save(); }\n void T(Repo r) { cache.Save(); r?.Db.Save(); }\n}\n");
    let dbp = index(&root);
    let c = db::open_ro(&dbp).unwrap();
    assert_eq!(callers_of(&c, "a/Db.cs:3"), vec!["u/Alias.cs:M", "u/Use.cs:P", "u/Use.cs:R", "u/Use.cs:S", "u/Use.cs:T"]);
    assert_eq!(callers_of(&c, "a/Db.cs:7"), vec!["u/Use.cs:Q"]);
    assert_eq!(callers_of(&c, "b/Other.cs:3"), vec!["u/Use.cs:T"]);
    assert!(callers_of(&c, "b/Other.cs:6").is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn csharp_binding_follows_elements_inferred_vars_and_indexers() {
    let root = tmp("cselem");
    // `Go` exists on two unrelated types: only the declared types tell them apart.
    write(&root, "m/Item.cs", "namespace M;\npublic class Item {\n public void Go() { }\n}\n");
    write(&root, "m/Other.cs", "namespace M;\npublic class Other {\n public void Go() { }\n}\n");
    write(
        &root,
        "m/Store.cs",
        "namespace M;\npublic class Store {\n public List<Item> Items { get; }\n public Dictionary<string, Item> ByName { get; }\n public Item[] Arr;\n public Item this[int i] => null;\n public Item Make() => null;\n public Task<Item> MakeAsync() => null;\n public Other Alt() => null;\n public Box<Item> B { get; }\n}\npublic class Box<[Attr] T> where T : class {\n public T Get() => null;\n public T Val { get; }\n}\npublic class Base {\n public Store Store { get; }\n}\n",
    );
    write(
        &root,
        "u/Use.cs",
        "namespace M;\nclass Use : Base {\n void Each(Store s) { foreach (var i in s.Items) { i.Go(); } }\n void Index(Store s) { s.Items[0].Go(); s.ByName[\"k\"].Go(); s.Arr[1].Go(); s[2].Go(); }\n void Linq(Store s) { s.Items.Where(x => x.Go2()).First().Go(); s.Items.ForEach(it => it.Go()); }\n void Infer(Store s) { var a = s.Make(); a.Go(); var b = s.Alt(); b.Go(); }\n async Task Wait(Store s) { var m = await s.MakeAsync(); m.Go(); }\n void Mine() { var m = Mk(); m.Go(); Store.Make().Go(); }\n Item Mk() => null;\n void Inherited() { Store.Items[0].Go(); }\n void Gen(Store s) { s.B.Get().Go(); s.B.Val.Go(); }\n void Library(Store s) { var n = s.Items.Count(); n.ToString(); s.Items.Add(null); }\n}\n",
    );
    let dbp = index(&root);
    let c = db::open_ro(&dbp).unwrap();
    let item = callers_of(&c, "m/Item.cs:3");
    let other = callers_of(&c, "m/Other.cs:3");
    // Each(foreach), Index x4, Linq x2, Infer(a), Wait, Mine x2, Inherited, Gen x2 (type arguments).
    let mut want = vec!["u/Use.cs:Each"];
    want.extend(["u/Use.cs:Index"; 4]);
    want.extend(["u/Use.cs:Linq"; 2]);
    want.extend(["u/Use.cs:Infer", "u/Use.cs:Wait", "u/Use.cs:Mine", "u/Use.cs:Mine", "u/Use.cs:Inherited", "u/Use.cs:Gen", "u/Use.cs:Gen"]);
    want.sort();
    assert_eq!(item, want);
    assert_eq!(other, vec!["u/Use.cs:Infer"], "b = s.Alt() is an Other");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn csharp_type_used_only_for_a_member_access_is_a_reference() {
    let f = facts(
        Lang::CSharp,
        "class A {\n int Count;\n void M(Item item) {\n  var x = Limits.Max + Mode.Fast + item.Size + Count.ToString() + local.Foo;\n  Item Local = null; Local.Go();\n }\n}\n",
    );
    let used: Vec<&str> = f.refs.iter().filter(|r| r.kind == R_TYPE && r.line == 4).map(|r| r.name.as_str()).collect();
    assert_eq!(used, vec!["Limits", "Mode"], "locals, parameters, fields and lower-case names are not types");
    assert!(f.refs.iter().filter(|r| r.kind == R_TYPE && r.line == 5).all(|r| r.name == "Item"), "a capitalised local is a variable");

    let root = tmp("csuse");
    write(&root, "w/Limits.cs", "namespace W;\npublic static class Limits {\n public const int Max = 3;\n}\n");
    write(&root, "u/Use.cs", "using W;\nnamespace App;\nclass Use { int M() { return Limits.Max + 1; } }\n");
    let dbp = index(&root);
    let c = db::open_ro(&dbp).unwrap();
    let t = query::resolve_target(&c, "w/Limits.cs:2", &sc()).unwrap();
    let hits = query::referrers(&c, &[t], &[R_TYPE], 20, &sc()).unwrap();
    assert_eq!(hits.iter().map(|h| h.site_path.as_str()).collect::<Vec<_>>(), vec!["u/Use.cs"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn csharp_properties_have_their_own_kind_and_stay_callable() {
    let f = facts(Lang::CSharp, "class A {\n public int Size { get; set; }\n public int Twice => Helper() * 2;\n int Helper() { return 1; }\n}\n");
    let kind = |n: &str| f.defs.iter().find(|d| d.name == n).map(|d| d.kind);
    assert_eq!(kind("Size"), Some(D_PROP));
    assert_eq!(kind("Twice"), Some(D_PROP));
    assert_eq!(kind("Helper"), Some(D_FUNC));
    assert_eq!(def_kind_name(D_PROP), "property");

    let root = tmp("csprop");
    write(&root, "A.cs", "namespace P;\npublic class A {\n public int Twice => Helper() * 2;\n int Helper() { return 1; }\n}\npublic class U { int M(A a) { return a.Twice; } }\n");
    let dbp = index(&root);
    let c = db::open_ro(&dbp).unwrap();
    // A property is found by kind, and a property body's calls belong to it.
    let hits = query::search(&c, "Twice", def_kind_from_name("property"), 10, &sc()).unwrap();
    assert_eq!(hits.len(), 1);
    let t = query::resolve_target(&c, "A.cs:4", &sc()).unwrap();
    let callers = query::referrers(&c, &[t], &[R_CALL], 20, &sc()).unwrap();
    assert_eq!(callers.iter().filter_map(|h| h.symbol.as_deref()).collect::<Vec<_>>(), vec!["Twice"]);
    let _ = std::fs::remove_dir_all(&root);
}

// ---- C: arch directories and preprocessor conditions ---------------------------------

fn plat_of(f: &Facts, name: &str) -> Option<String> {
    crate::plat::describe(f.defs.iter().find(|d| d.name == name).unwrap().plat)
}

#[test]
fn c_ifdef_blocks_restrict_definitions() {
    let f = facts(
        Lang::C,
        "#ifdef _WIN32\nvoid w(void){}\n#elif defined(__linux__) && !defined(__ANDROID__)\nvoid l(void){}\n#else\nvoid o(void){}\n#endif\n\
         #ifndef __APPLE__\nvoid na(void){}\n#else\nvoid ap(void){}\n#endif\n\
         #if IS_ENABLED(CONFIG_X86) || defined(CONFIG_ARM64)\nvoid xa(void){}\n#endif\n\
         #if defined(FOO)\nvoid unk(void){}\n#endif\n\
         #if defined(__linux__) && defined(FOO)\nvoid lf(void){}\n#else\nvoid not_lf(void){}\n#endif\n\
         void plain(void){}\n",
    );
    assert_eq!(plat_of(&f, "w").as_deref(), Some("windows"));
    assert_eq!(plat_of(&f, "l").as_deref(), Some("linux"));
    let o = plat_of(&f, "o").unwrap();
    assert!(!o.contains("windows"), "else of the first branch: {o}");
    assert!(o.contains("linux"), "the elif test was not exact, so linux stays: {o}");
    assert!(!plat_of(&f, "na").unwrap().contains("darwin"));
    assert_eq!(plat_of(&f, "ap").as_deref(), Some("darwin"));
    assert_eq!(plat_of(&f, "xa").as_deref(), Some("amd64,i386,arm64"));
    assert_eq!(plat_of(&f, "unk"), None, "unknown conditions do not restrict");
    assert_eq!(plat_of(&f, "lf").as_deref(), Some("linux"));
    assert_eq!(plat_of(&f, "not_lf"), None, "the else of a partly unknown test is unrestricted");
    assert_eq!(plat_of(&f, "plain"), None);
}

#[test]
fn c_arch_directories() {
    use crate::plat::{from_path, named, ALL};
    let c = Lang::C;
    assert_eq!(from_path(c, "arch/x86/kernel/irq.c"), named("x86").unwrap());
    assert_eq!(from_path(c, "arch/arm64/mm/fault.c"), named("arm64").unwrap());
    assert_eq!(from_path(c, "tools/perf/arch/powerpc/util/x.c"), named("ppc").unwrap());
    assert_eq!(from_path(c, "drivers/net/arch.c"), ALL);
    assert_eq!(from_path(c, "arch/unknown/x.c"), ALL);
    // Odin file-name suffixes still only know Odin's names.
    assert_eq!(from_path(Lang::Odin, "a/x_sh.odin"), ALL);
}

#[test]
fn c_arch_variants_resolve_by_architecture() {
    let root = tmp("carch");
    write(&root, "arch/x86/irq.c", "void arch_irq_enable(void) {}\nvoid x86_only(void) { arch_irq_enable(); }\n");
    write(&root, "arch/arm64/irq.c", "void arch_irq_enable(void) {}\nvoid arm_only(void) { arch_irq_enable(); }\n");
    write(&root, "kernel/sched.c", "void arch_irq_enable(void);\nvoid schedule(void) { arch_irq_enable(); }\n");
    let dbp = index(&root);
    let c = db::open_ro(&dbp).unwrap();
    let x86 = query::resolve_target(&c, "arch/x86/irq.c:1", &sc()).unwrap();
    let arm = query::resolve_target(&c, "arch/arm64/irq.c:1", &sc()).unwrap();
    let callers = |t: &query::DefRow, sc: &query::Scope| {
        let mut v: Vec<(String, bool)> =
            query::referrers(&c, &[t.clone()], &[R_CALL], 20, sc).unwrap().iter().map(|h| (h.symbol.clone().unwrap(), h.ambiguous)).collect();
        v.sort();
        v
    };
    // As amd64 (the test scope): generic code calls the x86 variant; each arch file its own.
    assert_eq!(callers(&x86, &sc()), vec![("schedule".to_string(), false), ("x86_only".to_string(), false)]);
    assert_eq!(callers(&arm, &sc()), vec![("arm_only".to_string(), false)]);
    // As arm64, generic code switches.
    let as_arm = query::Scope { tests: false, target: crate::plat::named("arm64").unwrap() };
    assert_eq!(callers(&arm, &as_arm), vec![("arm_only".to_string(), false), ("schedule".to_string(), false)]);
    assert_eq!(callers(&x86, &as_arm), vec![("x86_only".to_string(), false)]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn csharp_binding_follows_out_vars_tuples_and_conditionals() {
    let root = tmp("csgaps");
    write(&root, "m/Item.cs", "namespace M;\npublic class Item {\n public void Go() { }\n}\n");
    write(&root, "m/Other.cs", "namespace M;\npublic class Other {\n public void Go() { }\n}\n");
    write(
        &root,
        "m/Store.cs",
        "namespace M;\npublic class Store {\n public Dictionary<string, Item> ByName { get; }\n public bool TryFind(int k, out Item r) { r = null; return false; }\n public (Item it, Other ot) Pair() => default;\n public Task<(Item, Other)> PairAsync() => null;\n public List<(Item, Other)> Pairs { get; }\n}\n",
    );
    write(
        &root,
        "u/Use.cs",
        "namespace M;\nclass Use {\n Item _x;\n \
         void Out(Store s) { if (s.ByName.TryGetValue(\"k\", out var v)) v.Go(); if (s.TryFind(1, out var f)) f.Go(); if (s.TryFind(1, out Item g)) g.Go(); }\n \
         void Tup(Store s) { var (a, b) = s.Pair(); a.Go(); b.Go(); var p = s.Pair(); p.it.Go(); p.Item2.Go(); (Item x, Other y) = s.Pair(); x.Go(); y.Go(); }\n \
         async Task Async(Store s) { var (a, b) = await s.PairAsync(); a.Go(); b.Go(); }\n \
         void Each(Store s) { foreach (var (a, b) in s.Pairs) { a.Go(); b.Go(); } foreach (var (k, v) in s.ByName) { v.Go(); } }\n \
         void Cond(bool c) { var a = c ? new Item() : null; a.Go(); var b = _x ?? new Item(); b.Go(); var d = c ? null : new Other(); d.Go(); (c ? new Item() : _x).Go(); }\n}\n",
    );
    let dbp = index(&root);
    let c = db::open_ro(&dbp).unwrap();
    let item = callers_of(&c, "m/Item.cs:3");
    let other = callers_of(&c, "m/Other.cs:3");
    // Item: Out x3; Tup a, p.it, x; Async a; Each a, v; Cond a, b, the parenthesised one.
    let mut want = vec!["u/Use.cs:Out"; 3];
    want.extend(["u/Use.cs:Tup"; 3]);
    want.push("u/Use.cs:Async");
    want.extend(["u/Use.cs:Each"; 2]);
    want.extend(["u/Use.cs:Cond"; 3]);
    want.sort();
    assert_eq!(item, want, "Item callers");
    // Other: Tup b, p.Item2, y; Async b; Each b; Cond d.
    let mut want = vec!["u/Use.cs:Tup"; 3];
    want.push("u/Use.cs:Async");
    want.push("u/Use.cs:Each");
    want.push("u/Use.cs:Cond");
    want.sort();
    assert_eq!(other, want, "Other callers");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn csharp_nested_types_are_found_by_their_written_path() {
    let root = tmp("csnest");
    write(&root, "m/Outer.cs", "namespace M;\npublic class Outer {\n public class Inner {\n  public static void Go() { }\n  public const int X = 1;\n }\n}\n");
    write(&root, "m/Elsewhere.cs", "namespace M;\npublic class Elsewhere {\n public class Inner {\n  public static void Go() { }\n }\n}\n");
    write(
        &root,
        "u/Use.cs",
        "namespace M;\nclass Use {\n void A() { Outer.Inner.Go(); }\n void B() { Elsewhere.Inner.Go(); }\n void C() { var n = Outer.Inner.X; }\n void D() { M.Outer.Inner.Go(); }\n void E() { var i = new Outer.Inner(); }\n}\n",
    );
    let dbp = index(&root);
    let c = db::open_ro(&dbp).unwrap();
    assert_eq!(callers_of(&c, "m/Outer.cs:4"), vec!["u/Use.cs:A", "u/Use.cs:D"], "Outer.Inner.Go");
    assert_eq!(callers_of(&c, "m/Elsewhere.cs:4"), vec!["u/Use.cs:B"], "Elsewhere.Inner.Go");
    let inner = query::resolve_target(&c, "m/Outer.cs:3", &sc()).unwrap();
    let hits = query::referrers(&c, &[inner], &[R_TYPE, R_NEW], 20, &sc()).unwrap();
    let mut lines: Vec<u32> = hits.iter().filter(|h| h.site_path == "u/Use.cs").map(|h| h.site_line).collect();
    lines.sort();
    lines.dedup();
    // Every written `Outer.Inner` (lines 3, 5, 6, 7) names Outer's type; line 4 is Elsewhere's.
    assert_eq!(lines, vec![3, 5, 6, 7], "references to Outer.Inner");
    let _ = std::fs::remove_dir_all(&root);
}

// ---- language-server enrichment ---------------------------------------------------

/// A fake language server: `argv[2]` maps a 0-based request line to the definition it answers
/// (`["path", line0]` inside the repository, `"external"` for a library, absent: no answer).
/// It asks the client for configuration and fails the first request with ContentModified, as
/// real servers do while they load.
const FAKE_LSP: &str = r#"
import sys, json
root, mapping = sys.argv[1], json.loads(sys.argv[2])
inp, out = sys.stdin.buffer, sys.stdout.buffer
def read():
    n = None
    while True:
        line = inp.readline()
        if not line: return None
        line = line.strip()
        if not line: break
        k, _, v = line.decode().partition(":")
        if k.lower() == "content-length": n = int(v)
    return json.loads(inp.read(n))
def send(o):
    b = json.dumps(o).encode()
    out.write(b"Content-Length: %d\r\n\r\n" % len(b) + b); out.flush()
busy = True
while True:
    m = read()
    if m is None: break
    meth = m.get("method")
    if meth == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"capabilities": {}}})
    elif meth == "textDocument/definition":
        if busy:
            busy = False
            send({"jsonrpc": "2.0", "id": 900, "method": "workspace/configuration", "params": {"items": [{}, {}]}})
            reply = read()
            assert reply["id"] == 900 and reply["result"] == [None, None], reply
            send({"jsonrpc": "2.0", "id": m["id"], "error": {"code": -32801, "message": "content modified"}})
            continue
        t = mapping.get(str(m["params"]["position"]["line"]))
        if t is None:
            res = None
        elif t == "external":
            res = [{"uri": "csharp:/metadata/projects/x/System.dll/File.cs", "range": {"start": {"line": 9, "character": 0}, "end": {"line": 9, "character": 4}}}]
        else:
            res = [{"targetUri": "file://" + root + "/" + t[0], "targetRange": {"start": {"line": t[1], "character": 0}, "end": {"line": t[1] + 1, "character": 0}},
                    "targetSelectionRange": {"start": {"line": t[1], "character": 16}, "end": {"line": t[1], "character": 18}}}]
        send({"jsonrpc": "2.0", "id": m["id"], "result": res})
    elif meth == "shutdown":
        send({"jsonrpc": "2.0", "id": m["id"], "result": None})
    elif meth == "exit":
        break
"#;

#[test]
fn language_server_answers_replace_ambiguous_bindings() {
    if std::process::Command::new("python3").arg("--version").output().is_err() {
        eprintln!("python3 missing: skipping");
        return;
    }
    let root = tmp("lsp");
    write(&root, "m/Item.cs", "namespace M;\npublic class Item {\n public void Go() { }\n}\n");
    write(&root, "m/Other.cs", "namespace M;\npublic class Other {\n public void Go() { }\n}\n");
    // Two ambiguous calls: line 4 is really Item.Go; line 5 is a library method that merely shares the name.
    write(&root, "u/Use.cs", "namespace M;\nclass Use {\n void A() {\n  thing.Go();\n  file.Go();\n }\n}\n");
    let cache = tmp("lsp-cache");
    let canon = std::fs::canonicalize(&root).unwrap();
    let mapping = r#"{"3": ["m/Item.cs", 2], "4": "external"}"#;
    let eng = engine::Engine::new(engine::EngineOpts {
        workers: 2,
        budget_bytes: 1 << 20,
        max_file_bytes: 1 << 20,
        rescan_every: std::time::Duration::from_secs(1),
        cache_dir: cache.clone(),
        config_path: cache.join("repos.json"),
        watch: false,
        lsp_langs: vec![],
        lsp_mem_mb: 0,
    })
    .unwrap();
    let cmd = vec!["python3".to_string(), "-c".into(), FAKE_LSP.into(), canon.to_string_lossy().to_string(), mapping.into()];
    let mut lsp = std::collections::BTreeMap::new();
    lsp.insert("csharp".to_string(), cmd);
    let r = eng.track(engine::RepoCfg { id: "t".into(), root: root.clone(), submodules: vec![], all_submodules: false, excludes: vec![], lsp, sdk: None }).unwrap();
    eng.start();
    for _ in 0..200 {
        if r.state() == "ready" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(r.state(), "ready");

    let c = db::open_ro(&r.db_path).unwrap();
    assert_eq!(callers_of(&c, "m/Item.cs:3"), vec!["u/Use.cs:A?", "u/Use.cs:A?"], "both calls are ambiguous between Item.Go and Other.Go");
    drop(c);

    let st = enrich::enrich(&eng, "t", "u/Use.cs", true, true).unwrap();
    assert_eq!((st.asked, st.resolved, st.external, st.unknown), (2, 1, 1, 0), "{st:?}");
    assert!(st.error.is_none(), "{st:?}");

    let c = db::open_ro(&r.db_path).unwrap();
    assert_eq!(callers_of(&c, "m/Item.cs:3"), vec!["u/Use.cs:A"], "the language server picked Item.Go for line 4");
    assert!(callers_of(&c, "m/Other.cs:3").is_empty(), "line 5 is a library call");
    let refs = query::bound_refs(&c, "u/Use.cs", Some(4), &sc()).unwrap();
    assert!(refs.iter().any(|b| b.name == "Go" && b.lsp && !b.ambiguous && b.targets.len() == 1));
    drop(c);

    // Nothing is ambiguous any more: a second run asks nothing.
    let st = enrich::enrich(&eng, "t", "u/Use.cs", true, true).unwrap();
    assert_eq!(st.asked, 0, "{st:?}");

    // Editing the file drops the answers with the old references.
    write(&root, "u/Use.cs", "namespace M;\nclass Use {\n void A() {\n  thing.Go();\n  file.Go();\n }\n // changed\n}\n");
    for _ in 0..150 {
        let c = db::open_ro(&r.db_path).unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM lsp", [], |x| x.get(0)).unwrap();
        if n == 0 {
            break;
        }
        drop(c);
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let c = db::open_ro(&r.db_path).unwrap();
    let n: i64 = c.query_row("SELECT COUNT(*) FROM lsp", [], |x| x.get(0)).unwrap();
    assert_eq!(n, 0, "answers are dropped when their file is re-indexed");
    eng.lsp.stop();
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cache);
}

#[test]
fn language_server_over_the_memory_cap_is_stopped_while_it_loads() {
    // `sleep` never answers `initialize`; its memory is far over a 64 KiB cap.
    let root = tmp("lspcap");
    let t0 = std::time::Instant::now();
    let r = crate::lsp::Client::start(&["sleep".into(), "30".into()], &root, std::time::Duration::from_secs(20), 64);
    let err = r.err().expect("must fail").to_string();
    assert!(err.contains("memory cap"), "{err}");
    assert!(t0.elapsed() < std::time::Duration::from_secs(10), "stopped promptly: {:?}", t0.elapsed());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn procedures_passed_as_values_are_references_to_them() {
    let root = tmp("fnval");
    // Odin: as an argument, stored in a field, assigned, returned. A local of the same name is no reference.
    write(
        &root,
        "o/a.odin",
        "package o\nworker :: proc(t: ^int) {}\nhandler :: proc() {}\nother :: proc() {}\nstart :: proc() {\n\tth := thread.create(worker)\n\tx.cb = handler\n\tcfg := Cfg{cb = other}\n}\nlocal :: proc(worker: int) {\n\tfoo(worker)\n}\n",
    );
    // Rust: an argument, and a closure parameter that hides the function.
    write(&root, "r/lib.rs", "fn job() {}\nfn run() { spawn(job); let f = job; }\nfn skip(job: i32) { use_it(job); }\n");
    // C: pthread_create(&t, 0, worker, 0) and a function table.
    write(&root, "c/m.c", "void worker(void *p) {}\nvoid open_fn(void) {}\nstruct ops o = { .open = open_fn };\nvoid go(void) { pthread_create(&t, 0, worker, 0); }\n");
    // C#: a method group.
    write(&root, "s/S.cs", "class S {\n void OnDone() { }\n void Run(int x) { Task.Run(OnDone); Task.Run(x); }\n}\n");
    let dbp = index(&root);
    let c = db::open_ro(&dbp).unwrap();
    let n: i64 = c.query_row("SELECT COUNT(*) FROM refs WHERE kind=5", [], |r| r.get(0)).unwrap();
    assert!(n > 0, "R_FN refs are stored: {n}");
    assert_eq!(callers_of(&c, "o/a.odin:2"), vec!["o/a.odin:start"], "worker passed to thread.create; the same-named parameter is not it");
    assert_eq!(callers_of(&c, "o/a.odin:3"), vec!["o/a.odin:start"], "handler assigned");
    assert_eq!(callers_of(&c, "o/a.odin:4"), vec!["o/a.odin:start"], "other in a struct literal");
    assert_eq!(callers_of(&c, "r/lib.rs:1"), vec!["r/lib.rs:run", "r/lib.rs:run"], "job passed and assigned in Rust (two sites); the parameter in skip is not it");
    assert_eq!(callers_of(&c, "c/m.c:1"), vec!["c/m.c:go"], "worker passed to pthread_create");
    assert_eq!(callers_of(&c, "s/S.cs:2"), vec!["s/S.cs:Run"], "method group");
    // What the function passes shows up as an outgoing edge of the caller.
    let start = query::resolve_target(&c, "o/a.odin:5", &sc()).unwrap();
    let out = query::callees(&c, &start, 50, &sc()).unwrap();
    assert!(out.iter().any(|h| h.passed), "callees lists passed procedures as `passes`");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn names_the_project_cannot_bind_are_looked_up_in_the_sdk_sources() {
    // Odin: `core:thread` is the directory core/thread of the SDK checkout.
    let sdk = tmp("sdkodin");
    write(&sdk, "core/thread/thread.odin", "package thread\ncreate :: proc(p: proc(^int)) -> ^int { return nil }\nstart :: proc(t: ^int) {}\n");
    write(&sdk, "core/os/os.odin", "package os\ncreate :: proc() {}\n");
    write(&sdk, "tests/core/thread/t.odin", "package t\ncreate :: proc() {}\n");
    let sdb = index(&sdk);
    let proj = tmp("projodin");
    write(&proj, "main.odin", "package main\nimport \"core:thread\"\nimport mine \"mine\"\nstart :: proc() {\n\tth := thread.create(worker)\n\tmine.go()\n}\nworker :: proc(t: ^int) {}\n");
    let pdb = index(&proj);
    let pc = db::open_ro(&pdb).unwrap();
    let refs = query::bound_refs(&pc, "main.odin", Some(5), &sc()).unwrap();
    let create = refs.iter().find(|b| b.name == "create").expect("create is a reference");
    assert!(create.targets.is_empty(), "the project does not define create");
    let h = create.sdk.clone().expect("an import of core:thread gives a hint");
    assert_eq!(h.module, "core/thread");
    let sc_ = db::open_ro(&sdb).unwrap();
    let defs = query::sdk_defs(&sc_, &h, "create").unwrap();
    assert_eq!(defs.iter().map(|d| d.path.as_str()).collect::<Vec<_>>(), vec!["core/thread/thread.odin"], "not core/os, not the SDK's tests");
    // A package of the project itself is no SDK name.
    let refs = query::bound_refs(&pc, "main.odin", Some(6), &sc()).unwrap();
    assert!(refs.iter().all(|b| b.sdk.is_none()), "mine.go is not an SDK collection");

    // Rust: a module of the standard library brought in by `use`, and a type with an associated function.
    let rsdk = tmp("sdkrust");
    write(&rsdk, "std/src/thread/mod.rs", "pub fn spawn<F>(f: F) {}\npub fn sleep() {}\n");
    write(&rsdk, "std/src/collections/hash/map.rs", "pub struct HashMap { }\nimpl HashMap {\n pub fn new() -> HashMap { HashMap {} }\n}\n");
    write(&rsdk, "std/src/vec.rs", "pub struct Vec { }\nimpl Vec {\n pub fn new() -> Vec { Vec {} }\n}\n");
    let rdb = index(&rsdk);
    let rproj = tmp("projrust");
    write(&rproj, "src/lib.rs", "use std::thread;\nuse std::collections::HashMap;\nuse std::thread::sleep;\nfn go() {\n thread::spawn(f);\n let m = HashMap::new();\n sleep();\n}\n");
    let rpdb = index(&rproj);
    let rc = db::open_ro(&rpdb).unwrap();
    let rsc = db::open_ro(&rdb).unwrap();
    let find = |line: u32, name: &str| {
        let refs = query::bound_refs(&rc, "src/lib.rs", Some(line), &sc()).unwrap();
        let b = refs.into_iter().find(|b| b.name == name).expect("reference");
        let h = b.sdk.expect("hint");
        query::sdk_defs(&rsc, &h, name).unwrap().iter().map(|d| format!("{}:{}", d.path, d.line)).collect::<Vec<_>>()
    };
    assert_eq!(find(5, "spawn"), vec!["std/src/thread/mod.rs:1"], "thread::spawn");
    assert_eq!(find(6, "new"), vec!["std/src/collections/hash/map.rs:3"], "HashMap::new, not Vec::new");
    assert_eq!(find(7, "sleep"), vec!["std/src/thread/mod.rs:2"], "use std::thread::sleep; sleep()");
    for d in [sdk, proj, rsdk, rproj] {
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[test]
fn csharp_binding_follows_switch_expressions_patterns_and_nested_tuples() {
    let root = tmp("cspat");
    write(&root, "m/Item.cs", "namespace M;\npublic class Item {\n public void Go() { }\n}\n");
    write(&root, "m/Other.cs", "namespace M;\npublic class Other {\n public void Go() { }\n}\n");
    write(
        &root,
        "m/Box.cs",
        "namespace M;\npublic class Box {\n public Item It { get; }\n public Other Ot { get; }\n public (Item, Other) Pair() => default;\n public (Item, (Other, Item)) Nest() => default;\n public List<(Item, (Other, Item))> Nests { get; }\n}\n",
    );
    write(
        &root,
        "u/Use.cs",
        "namespace M;\nclass Use {\n \
         void Nested(Box s) { var (a, (b, c)) = s.Nest(); a.Go(); b.Go(); c.Go(); }\n \
         void NestedEach(Box s) { foreach (var (a, (b, _)) in s.Nests) { a.Go(); b.Go(); } }\n \
         void Deconstruct(Box s) { (var x, var y) = s.Pair(); x.Go(); y.Go(); }\n \
         void Value(object o) { var r = o switch { Box => new Item(), _ => new Item() }; r.Go(); }\n \
         void ArmProps(object o) { var n = o switch { Box { It: var it } => it.Go(), Box { Ot: var ot } => ot.Go(), _ => 0 }; }\n \
         void IsProp(object o) { if (o is Box { Ot: var ot }) ot.Go(); if (o is Item { } g) g.Go(); }\n \
         void CaseVar(Item q) { switch (q) { case var v: v.Go(); break; } }\n \
         void Positional(Box s) { if (s.Pair() is (var a, var b)) { a.Go(); b.Go(); } }\n \
         void Deep(Box s) { if (s is { It: var i, Ot: var o }) { i.Go(); o.Go(); } }\n}\n",
    );
    let dbp = index(&root);
    let c = db::open_ro(&dbp).unwrap();
    let item = callers_of(&c, "m/Item.cs:3");
    let other = callers_of(&c, "m/Other.cs:3");
    let u = |m: &str| format!("u/Use.cs:{m}");
    let mut want = vec![u("Nested"), u("NestedEach"), u("Nested"), u("Deconstruct"), u("Value"), u("ArmProps"), u("IsProp"), u("CaseVar"), u("Positional"), u("Deep")];
    want.sort();
    assert_eq!(item, want, "Item callers");
    let mut want = vec![u("Nested"), u("NestedEach"), u("Deconstruct"), u("ArmProps"), u("IsProp"), u("Positional"), u("Deep")];
    want.sort();
    assert_eq!(other, want, "Other callers");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn engine_skips_missing_repo_in_config_and_keeps_others() {
    let valid = tmp("eng-valid");
    write(&valid, "a.odin", "package a\nhello :: proc() {}\n");
    let missing = tmp("eng-missing");
    let _ = std::fs::remove_dir_all(&missing);
    let cache = tmp("eng-cache");
    std::fs::create_dir_all(&cache).unwrap();
    let cfg = serde_json::json!([
        {"id": "missing", "root": missing, "submodules": [], "all_submodules": false, "excludes": [], "lsp": {}, "sdk": null},
        {"id": "valid", "root": valid, "submodules": [], "all_submodules": false, "excludes": [], "lsp": {}, "sdk": null}
    ]);
    std::fs::write(cache.join("repos.json"), cfg.to_string()).unwrap();

    let eng = engine::Engine::new(engine::EngineOpts {
        workers: 1,
        budget_bytes: 1 << 20,
        max_file_bytes: 1 << 20,
        rescan_every: std::time::Duration::from_secs(60),
        cache_dir: cache.clone(),
        config_path: cache.join("repos.json"),
        watch: false,
        lsp_langs: vec![],
        lsp_mem_mb: 0,
    })
    .expect("engine should skip missing repo instead of failing startup");

    let repos = eng.repos();
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0].cfg.id, "valid");

    let _ = std::fs::remove_dir_all(&valid);
    let _ = std::fs::remove_dir_all(&cache);
}

#[test]
fn concurrent_open_rw_waits_instead_of_failing_database_is_locked() {
    let cache = tmp("rw-lock");
    let dbp = cache.join("test.db");
    let c1 = db::open_rw(&dbp).unwrap();
    c1.execute_batch("BEGIN IMMEDIATE; INSERT INTO names(name) VALUES('alpha');").unwrap();

    let dbp2 = dbp.clone();
    let h = std::thread::spawn(move || {
        let c2 = db::open_rw(&dbp2)?;
        c2.execute("INSERT INTO names(name) VALUES('beta')", [])?;
        Ok::<(), anyhow::Error>(())
    });

    std::thread::sleep(std::time::Duration::from_millis(150));
    c1.execute_batch("COMMIT;").unwrap();
    h.join().unwrap().expect("concurrent open_rw + write should wait on busy_timeout");

    let c3 = db::open_ro(&dbp).unwrap();
    let n: i64 = c3.query_row("SELECT COUNT(*) FROM names", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 2);
    let _ = std::fs::remove_dir_all(&cache);
}
