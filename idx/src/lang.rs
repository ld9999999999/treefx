//! Supported languages and their tree-sitter grammars.

use tree_sitter::Language;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lang {
    Odin,
    CSharp,
    Rust,
    C,
}

impl Lang {
    pub fn from_path(path: &str) -> Option<Lang> {
        let ext = path.rsplit_once('.')?.1;
        Some(match ext {
            "odin" => Lang::Odin,
            "cs" => Lang::CSharp,
            "rs" => Lang::Rust,
            "c" | "h" => Lang::C,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Lang::Odin => "odin",
            Lang::CSharp => "csharp",
            Lang::Rust => "rust",
            Lang::C => "c",
        }
    }

    pub fn from_name(s: &str) -> Option<Lang> {
        Some(match s {
            "odin" => Lang::Odin,
            "csharp" => Lang::CSharp,
            "rust" => Lang::Rust,
            "c" => Lang::C,
            _ => return None,
        })
    }

    pub fn grammar(self) -> Language {
        match self {
            Lang::Odin => tree_sitter_odin::LANGUAGE.into(),
            Lang::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
            Lang::Rust => tree_sitter_rust::LANGUAGE.into(),
            Lang::C => tree_sitter_c::LANGUAGE.into(),
        }
    }

    /// Does the path look like test code? Directory names and file names are
    /// checked with each language's conventions; test functions inside
    /// ordinary files are flagged separately, from their attributes.
    pub fn is_test_path(self, path: &str) -> bool {
        let lower = path.to_lowercase();
        let mut segs: Vec<&str> = lower.split('/').collect();
        let file = segs.pop().unwrap_or("");
        if segs.iter().any(|s| dir_is_test(s)) {
            return true;
        }
        let stem = file.rsplit_once('.').map_or(file, |x| x.0);
        let common = stem == "test"
            || stem == "tests"
            || ["_test", "_tests", "-test", "-tests", "_kunit", "_selftest", ".test", ".tests"].iter().any(|x| stem.ends_with(x))
            || stem.starts_with("test_")
            || stem.starts_with("test-");
        match self {
            // `FooTests.cs`, `FooTest.cs`: capitalised, so `Latest.cs` is not a test.
            Lang::CSharp => {
                let orig = path.rsplit('/').next().unwrap_or(path);
                let orig = orig.rsplit_once('.').map_or(orig, |x| x.0);
                common || orig.ends_with("Tests") || orig.ends_with("Test")
            }
            _ => common,
        }
    }
}

fn dir_is_test(s: &str) -> bool {
    matches!(s, "test" | "tests" | "testing" | "__tests__" | "testdata" | "selftests" | "unittests" | "unit_tests" | "kunit" | "benches")
        || [".tests", ".test", ".unittests", ".integrationtests", "-test", "-tests", "_test", "_tests"].iter().any(|x| s.ends_with(x))
        || s.starts_with("test_")
        || s.starts_with("test-")
}
