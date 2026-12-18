use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    TypeScript,
    JavaScript,
    Python,
    Go,
    Rust,
    Java,
}

impl Language {
    pub fn from_path(path: &Path) -> Option<Self> {
        let file_name = path.file_name()?.to_str()?;
        if file_name.ends_with(".d.ts")
            || file_name.ends_with(".d.mts")
            || file_name.ends_with(".d.cts")
        {
            return None;
        }
        let ext = path.extension()?.to_str()?;
        match ext {
            "ts" | "tsx" | "mts" | "cts" => Some(Self::TypeScript),
            "js" | "jsx" | "mjs" | "cjs" => Some(Self::JavaScript),
            "py" => Some(Self::Python),
            "go" => Some(Self::Go),
            "rs" => Some(Self::Rust),
            "java" => Some(Self::Java),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct Span {
    pub start_line: usize,
    pub end_line: usize,
}

impl Span {
    pub fn new(start_line: usize, end_line: usize) -> Self {
        Self {
            start_line,
            end_line: end_line.max(start_line),
        }
    }

    pub fn line_count(&self) -> usize {
        self.end_line.saturating_sub(self.start_line) + 1
    }

    pub fn overlaps(&self, changed_lines: &[Span]) -> bool {
        changed_lines
            .iter()
            .any(|hunk| self.start_line <= hunk.end_line && hunk.start_line <= self.end_line)
    }

    pub fn contains_span(&self, other: &Span) -> bool {
        self.start_line <= other.start_line && other.end_line <= self.end_line
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundaryKind {
    HttpOrRpcHandler,
    CliEntrypoint,
    DeserializationOrIo,
    PublicApiSurface,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrapPattern {
    EmptyCatch,
    SilentFallbackReturn,
    CatchLogAndRethrowSame,
    CatchLogAndWrapRethrow,
    CatchLogAndSwallow,
    DiscardedResultOrError,
    BroadExceptionCapture,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExceptionTrapIr {
    pub span: Span,
    pub try_span: Option<Span>,
    pub pattern: TrapPattern,
    pub caught_type: Option<String>,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardPattern {
    RuntimeTypeCheck,
    RedundantNullCheck,
    SilentDefaultFallback,
    DynamicAttrLookupWithFallback,
    DefensiveCloneOrUnwrapDefault,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefensiveGuardIr {
    pub span: Span,
    pub pattern: GuardPattern,
    pub subject: Option<String>,
    /// True ONLY when `subject` directly binds to a parameter whose static type is proven non-null & non-union.
    pub proven_non_null_param: bool,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeEscapeIr {
    pub span: Span,
    pub kind: String,
    pub is_unsafe_or_structural: bool,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MagicLiteralIr {
    pub span: Span,
    pub value: String,
    pub context: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerboseIdentifierIr {
    pub span: Span,
    pub name: String,
    pub word_segments: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtreeHashIr {
    pub span: Span,
    pub structural_hash: u64,
    pub node_count: usize,
    pub preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommentIr {
    pub span: Span,
    pub text: String,
    pub adjacent_code: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParamIr {
    pub name: String,
    pub raw_type: Option<String>,
    pub has_concrete_non_null_type: bool,
    pub is_nullable_or_union: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallSiteIr {
    pub callee_short: String,
    pub qualifier: Option<String>,
    pub is_method_call: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeDeclIr {
    pub name: String,
    pub span: Span,
    pub is_interface: bool,
    pub is_struct: bool,
    pub is_exported: bool,
    pub method_names: Vec<String>,
    pub implemented_interfaces: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionIr {
    pub id_key: String,
    pub name: String,
    pub enclosing_type: Option<String>,
    pub is_trait_impl: bool,
    pub in_test_context: bool,
    pub has_decorators_or_modifiers: bool,
    pub span: Span,
    pub params: Vec<ParamIr>,
    pub is_exported: bool,
    pub is_private_member: bool,
    pub max_nesting_depth: usize,
    pub branch_count: usize,
    pub direct_boundaries: Vec<BoundaryKind>,
    pub io_call_spans: Vec<Span>,
    /// Parameters directly fed into deserialization calls (e.g. `JSON.parse(raw)` -> `"raw"`).
    pub deserialized_inputs: Vec<String>,
    pub calls: Vec<CallSiteIr>,
    pub value_ident_refs: Vec<String>,
    pub forwards_directly_to: Option<String>,
    pub exception_traps: Vec<ExceptionTrapIr>,
    pub defensive_guards: Vec<DefensiveGuardIr>,
    pub type_escapes: Vec<TypeEscapeIr>,
    pub magic_literals: Vec<MagicLiteralIr>,
    pub verbose_identifiers: Vec<VerboseIdentifierIr>,
    pub subtree_hashes: Vec<SubtreeHashIr>,
}

impl FunctionIr {
    pub fn has_strict_typed_params(&self) -> bool {
        !self.params.is_empty() && self.params.iter().all(|p| p.has_concrete_non_null_type)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileIr {
    pub path: String,
    pub language: Language,
    pub total_lines: usize,
    pub functions: Vec<FunctionIr>,
    pub type_decls: Vec<TypeDeclIr>,
    pub file_level_escapes: Vec<TypeEscapeIr>,
    pub comments: Vec<CommentIr>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub ident_mentions: HashMap<String, usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Ord, PartialOrd, Serialize, Deserialize)]
pub enum SurgeryTier {
    /// Deterministic, behavior-preserving noise removal (auto-apply + `occam verify` gate).
    L1,
    /// Contract, error-propagation, uncertain field nullability, or structural split (propose for sign-off).
    L2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    SwallowedException,
    ParanoidInternalGuard,
    TypeEscape,
    SingleUseWrapper,
    DuplicateAstBlock,
    NarratingComment,
    BloatedFunction,
    VerboseOrMagicNoise,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustContext {
    pub boundary_distance: Option<usize>,
    pub hard_boundary_distance: Option<usize>,
    pub public_api_distance: Option<usize>,
    pub nearest_root_kind: Option<BoundaryKind>,
    pub direct_boundaries: Vec<BoundaryKind>,
    pub internal_callers: Vec<String>,
    pub total_call_sites: usize,
    pub has_strict_typed_params: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceFinding {
    pub id: String,
    pub tier: SurgeryTier,
    pub kind: FindingKind,
    pub file: String,
    pub language: Language,
    pub function: Option<String>,
    pub span: Span,
    pub summary: String,
    pub evidence: serde_json::Value,
    pub trust_context: Option<TrustContext>,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkippedFile {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileFindingCount {
    pub file: String,
    pub count: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AnalysisSummary {
    pub files_scanned: usize,
    pub files_skipped: usize,
    pub skipped_generated_files: usize,
    pub functions_scanned: usize,
    pub total_lines_scanned: usize,
    pub l1_auto_trim_candidates: usize,
    pub l2_structural_review_candidates: usize,
    pub by_kind: BTreeMap<String, usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub top_files: Vec<FileFindingCount>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_details: Vec<SkippedFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceReport {
    pub philosophy: &'static str,
    pub scope: String,
    pub summary: AnalysisSummary,
    pub findings: Vec<EvidenceFinding>,
}
