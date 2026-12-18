use crate::ir::Language;
use std::path::Path;
use std::sync::OnceLock;
use tree_sitter::Query;

const TS_SCM: &str = include_str!("../../queries/typescript.scm");
const JS_SCM: &str = include_str!("../../queries/javascript.scm");
const PY_SCM: &str = include_str!("../../queries/python.scm");
const GO_SCM: &str = include_str!("../../queries/go.scm");
const RS_SCM: &str = include_str!("../../queries/rust.scm");
const JAVA_SCM: &str = include_str!("../../queries/java.scm");

static TS_QUERY: OnceLock<Query> = OnceLock::new();
static TSX_QUERY: OnceLock<Query> = OnceLock::new();
static JS_QUERY: OnceLock<Query> = OnceLock::new();
static PY_QUERY: OnceLock<Query> = OnceLock::new();
static GO_QUERY: OnceLock<Query> = OnceLock::new();
static RS_QUERY: OnceLock<Query> = OnceLock::new();
static JAVA_QUERY: OnceLock<Query> = OnceLock::new();

pub fn ts_language(lang: Language, path: &Path) -> tree_sitter::Language {
    match lang {
        Language::TypeScript => {
            if is_tsx_path(path) {
                tree_sitter_typescript::LANGUAGE_TSX.into()
            } else {
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
            }
        }
        Language::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
        Language::Python => tree_sitter_python::LANGUAGE.into(),
        Language::Go => tree_sitter_go::LANGUAGE.into(),
        Language::Rust => tree_sitter_rust::LANGUAGE.into(),
        Language::Java => tree_sitter_java::LANGUAGE.into(),
    }
}

pub fn compiled_query(lang: Language, path: &Path) -> &'static Query {
    match lang {
        Language::TypeScript => {
            if is_tsx_path(path) {
                TSX_QUERY.get_or_init(|| {
                    Query::new(&tree_sitter_typescript::LANGUAGE_TSX.into(), TS_SCM)
                        .expect("valid tsx query")
                })
            } else {
                TS_QUERY.get_or_init(|| {
                    Query::new(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(), TS_SCM)
                        .expect("valid typescript query")
                })
            }
        }
        Language::JavaScript => JS_QUERY.get_or_init(|| {
            Query::new(&tree_sitter_javascript::LANGUAGE.into(), JS_SCM)
                .expect("valid javascript query")
        }),
        Language::Python => PY_QUERY.get_or_init(|| {
            Query::new(&tree_sitter_python::LANGUAGE.into(), PY_SCM).expect("valid python query")
        }),
        Language::Go => GO_QUERY.get_or_init(|| {
            Query::new(&tree_sitter_go::LANGUAGE.into(), GO_SCM).expect("valid go query")
        }),
        Language::Rust => RS_QUERY.get_or_init(|| {
            Query::new(&tree_sitter_rust::LANGUAGE.into(), RS_SCM).expect("valid rust query")
        }),
        Language::Java => JAVA_QUERY.get_or_init(|| {
            Query::new(&tree_sitter_java::LANGUAGE.into(), JAVA_SCM).expect("valid java query")
        }),
    }
}

fn is_tsx_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("tsx"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn compiles_all_scm_queries_cleanly() {
        let _ = compiled_query(Language::TypeScript, Path::new("a.ts"));
        let _ = compiled_query(Language::TypeScript, Path::new("a.tsx"));
        let _ = compiled_query(Language::JavaScript, Path::new("a.js"));
        let _ = compiled_query(Language::Python, Path::new("a.py"));
        let _ = compiled_query(Language::Go, Path::new("a.go"));
        let _ = compiled_query(Language::Rust, Path::new("a.rs"));
        let _ = compiled_query(Language::Java, Path::new("A.java"));
    }
}
