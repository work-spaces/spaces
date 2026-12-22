use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tantivy::collector::TopDocs;
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, FuzzyTermQuery, Occur, Query, RegexQuery, TermQuery,
};
use tantivy::schema::{
    FAST, Field, IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing, TextOptions, Value,
};
use tantivy::tokenizer::{LowerCaser, RegexTokenizer, TextAnalyzer};
use tantivy::{Index, IndexReader, ReloadPolicy, TantivyDocument, Term};

/// Bump whenever indexed fields, options, or analyzers change.
/// Stale on-disk indexes with a different version are automatically rebuilt.
pub const SEARCH_INDEX_SCHEMA_VERSION: u32 = 4;
pub const SPACES_CODE_ANALYZER: &str = "spaces_code";
pub const META_FILE_NAME: &str = "spaces_meta.json";
const ACTIVE_POINTER_FILE_NAME: &str = "spaces_active";
const VERSIONS_DIR_NAME: &str = ".versions";
const MAX_RETAINED_SUPERSEDED_VERSIONS: usize = 3;

static UNIQUE_PATH_COUNTER: AtomicU64 = AtomicU64::new(0);

const INDEX_WRITER_HEAP_BYTES: usize = 15_000_000;

const RULE_NAME_BOOST: f32 = 3.0;
const RULE_HELP_BOOST: f32 = 1.0;
const RULE_HASHTAG_BOOST: f32 = 6.0;
const INTERNAL_SCORE_FACTOR: f32 = 0.1;

const PREFIX_BOOST_FACTOR: f32 = 0.6;
const FUZZY_BOOST_FACTOR: f32 = 0.5;

const WORKFLOW_NAME_BOOST: f32 = 3.0;
const WORKFLOW_TARGET_BOOST: f32 = 2.0;
const WORKFLOW_URL_BOOST: f32 = 1.5;
const WORKFLOW_TEXT_BOOST: f32 = 1.0;
const WORKFLOW_CLONE_MODE_BOOST: f32 = 0.8;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchIndexMeta {
    pub schema_version: u32,
    pub digest: String,
    pub doc_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RulePhase {
    Run,
    Checkout,
}

impl RulePhase {
    pub fn as_str(self) -> &'static str {
        match self {
            RulePhase::Run => "run",
            RulePhase::Checkout => "checkout",
        }
    }

    fn from_str(value: &str) -> Self {
        match value {
            "checkout" => RulePhase::Checkout,
            _ => RulePhase::Run,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RuleDocument {
    pub name: String,
    pub source: String,
    pub help: String,
    pub phase: RulePhase,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RuleSearchHit {
    pub name: String,
    pub source: String,
    pub help: String,
    pub phase: RulePhase,
    pub score: f32,
}

#[derive(Debug, Clone, Default)]
pub struct RuleSearchOptions<'a> {
    pub query_terms: &'a [&'a str],
    pub include_checkout: bool,
    pub limit: usize,
}

#[derive(Debug, Clone, Default)]
pub struct WorkflowDocument {
    pub name: String,
    pub kind: String,
    pub workflow: Option<String>,
    pub script: Vec<String>,
    pub url: Option<String>,
    pub rev: Option<String>,
    pub rule_name: Option<String>,
    pub clone_mode: Option<String>,
    pub no_dissociate: Option<bool>,
    pub help: Option<String>,
    pub env: Vec<String>,
    pub store: Vec<(String, String)>,
    pub new_branch: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkflowSearchHit {
    pub name: String,
    pub kind: String,
    pub score: f32,
}

/// Extract `#hashtag` tokens from a rule help string.
pub fn help_hashtags(help_text: &str) -> Vec<&str> {
    help_text
        .match_indices('#')
        .filter_map(|(index, _)| {
            let remaining = &help_text[index + 1..];
            let tag_len = remaining
                .find(|ch: char| !ch.is_alphanumeric() && ch != '_' && ch != '-')
                .unwrap_or(remaining.len());
            (tag_len > 0).then_some(&remaining[..tag_len])
        })
        .collect()
}

/// Returns true if `keyword` (with optional leading `#`) matches `hashtag` ASCII case-insensitively.
pub fn keyword_matches_hashtag(keyword: &str, hashtag: &str) -> bool {
    keyword
        .strip_prefix('#')
        .unwrap_or(keyword)
        .eq_ignore_ascii_case(hashtag)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClassifiedQuery<'a> {
    pub prefix_filters: Vec<String>,
    pub path_filters: Vec<String>,
    pub search_terms: Vec<&'a str>,
}

/// Classify query terms using the same rules as `spaces query search`:
/// - `//...` -> hard prefix filter on raw lowercased label
/// - contains `/` or `:` -> hard substring filter on raw lowercased label
/// - everything else -> full-text search terms
pub fn classify_query_terms<'a>(terms: &'a [&'a str]) -> ClassifiedQuery<'a> {
    let mut classified = ClassifiedQuery::default();
    for term in terms {
        let trimmed = term.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("//") {
            classified.prefix_filters.push(trimmed.to_lowercase());
        } else if trimmed.contains('/') || trimmed.contains(':') {
            classified.path_filters.push(trimmed.to_lowercase());
        } else {
            classified.search_terms.push(trimmed);
        }
    }
    classified
}

fn build_spaces_code_analyzer() -> anyhow::Result<TextAnalyzer> {
    let tokenizer =
        RegexTokenizer::new(r"[\p{L}\p{N}]+").context("failed to build spaces_code tokenizer")?;
    Ok(TextAnalyzer::builder(tokenizer).filter(LowerCaser).build())
}

fn register_analyzers(index: &Index) -> anyhow::Result<()> {
    index
        .tokenizers()
        .register(SPACES_CODE_ANALYZER, build_spaces_code_analyzer()?);
    Ok(())
}

fn spaces_code_text_options(stored: bool) -> TextOptions {
    let indexing = TextFieldIndexing::default()
        .set_tokenizer(SPACES_CODE_ANALYZER)
        .set_index_option(IndexRecordOption::WithFreqsAndPositions);
    let opts = TextOptions::default().set_indexing_options(indexing);
    if stored { opts.set_stored() } else { opts }
}

fn tokenize_alnum_lower(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            current.extend(ch.to_lowercase());
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn escape_regex_literal(literal: &str) -> String {
    let mut escaped = String::with_capacity(literal.len());
    for ch in literal.chars() {
        if matches!(
            ch,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
        ) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn build_term_query(
    term: &str,
    fields: &[(Field, f32)],
    exact_string_fields: &[(Field, f32)],
    substring_string_fields: &[(Field, f32)],
    hashtag_field: Option<Field>,
) -> Option<Box<dyn Query>> {
    let tokens = tokenize_alnum_lower(term);
    let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();

    for token in &tokens {
        let len = token.chars().count();
        for &(field, boost) in fields {
            let term_obj = Term::from_field_text(field, token);
            clauses.push((
                Occur::Should,
                Box::new(BoostQuery::new(
                    Box::new(TermQuery::new(
                        term_obj.clone(),
                        IndexRecordOption::WithFreqs,
                    )),
                    boost,
                )),
            ));

            if len >= 2 {
                let pattern = format!("{}.*", escape_regex_literal(token));
                if let Ok(regex_query) = RegexQuery::from_pattern(&pattern, field) {
                    clauses.push((
                        Occur::Should,
                        Box::new(BoostQuery::new(
                            Box::new(regex_query),
                            boost * PREFIX_BOOST_FACTOR,
                        )),
                    ));
                }
            }

            let fuzzy_dist = if len >= 7 {
                Some(2)
            } else if len >= 4 {
                Some(1)
            } else {
                None
            };
            if let Some(dist) = fuzzy_dist {
                clauses.push((
                    Occur::Should,
                    Box::new(BoostQuery::new(
                        Box::new(FuzzyTermQuery::new(term_obj, dist, true)),
                        boost * FUZZY_BOOST_FACTOR,
                    )),
                ));
            }
        }
    }

    let raw_lower = term.to_lowercase();
    for &(field, boost) in exact_string_fields {
        let term_obj = Term::from_field_text(field, &raw_lower);
        clauses.push((
            Occur::Should,
            Box::new(BoostQuery::new(
                Box::new(TermQuery::new(term_obj, IndexRecordOption::Basic)),
                boost,
            )),
        ));
    }

    if !raw_lower.is_empty() {
        let pattern = format!(".*{}.*", escape_regex_literal(&raw_lower));
        for &(field, boost) in substring_string_fields {
            if let Ok(regex_query) = RegexQuery::from_pattern(&pattern, field) {
                clauses.push((
                    Occur::Should,
                    Box::new(BoostQuery::new(Box::new(regex_query), boost)),
                ));
            }
        }
    }

    if let Some(hf) = hashtag_field {
        let tag_lower = term.strip_prefix('#').unwrap_or(term).to_lowercase();
        if !tag_lower.is_empty() {
            let tag_term = Term::from_field_text(hf, &tag_lower);
            clauses.push((
                Occur::Should,
                Box::new(BoostQuery::new(
                    Box::new(TermQuery::new(tag_term, IndexRecordOption::Basic)),
                    RULE_HASHTAG_BOOST,
                )),
            ));
        }
    }

    if clauses.is_empty() {
        None
    } else {
        Some(Box::new(BooleanQuery::new(clauses)))
    }
}

fn read_meta(dir: &Path) -> Option<SearchIndexMeta> {
    let meta_path = dir.join(META_FILE_NAME);
    let content = fs::read_to_string(meta_path).ok()?;
    serde_json::from_str(&content).ok()
}

fn write_meta(dir: &Path, meta: &SearchIndexMeta) -> anyhow::Result<()> {
    let meta_path = dir.join(META_FILE_NAME);
    let content =
        serde_json::to_string_pretty(meta).context("failed to serialize search index meta")?;
    fs::write(&meta_path, content)
        .with_context(|| format!("failed to write {}", meta_path.display()))?;
    Ok(())
}

fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    let seq = UNIQUE_PATH_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{pid}-{nanos}-{seq}")
}

fn resolve_active_index_dir(target_dir: &Path) -> PathBuf {
    let pointer_path = target_dir.join(ACTIVE_POINTER_FILE_NAME);
    if let Ok(content) = fs::read_to_string(&pointer_path) {
        let version_name = content.trim();
        if !version_name.is_empty()
            && !version_name.contains('/')
            && !version_name.contains('\\')
            && version_name != "."
            && version_name != ".."
        {
            return target_dir.join(VERSIONS_DIR_NAME).join(version_name);
        }
    }
    target_dir.to_path_buf()
}

fn cleanup_superseded_versions(versions_dir: &Path, active_name: &str) {
    let Ok(read_dir) = fs::read_dir(versions_dir) else {
        return;
    };
    let mut others: Vec<(SystemTime, PathBuf)> = read_dir
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let file_name = entry.file_name();
            let name = file_name.to_str()?;
            if name == active_name || name.starts_with('.') {
                return None;
            }
            let meta = entry.metadata().ok()?;
            if !meta.is_dir() {
                return None;
            }
            Some((meta.modified().unwrap_or(UNIX_EPOCH), entry.path()))
        })
        .collect();
    if others.len() <= MAX_RETAINED_SUPERSEDED_VERSIONS {
        return;
    }
    others.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, stale_path) in others.into_iter().skip(MAX_RETAINED_SUPERSEDED_VERSIONS) {
        let _ = fs::remove_dir_all(stale_path);
    }
}

fn write_index_atomically<F>(target_dir: &Path, build_fn: F) -> anyhow::Result<PathBuf>
where
    F: FnOnce(&Path) -> anyhow::Result<()>,
{
    let versions_dir = target_dir.join(VERSIONS_DIR_NAME);
    fs::create_dir_all(&versions_dir).with_context(|| {
        format!(
            "failed to create index versions dir {}",
            versions_dir.display()
        )
    })?;

    let suffix = unique_suffix();
    let version_name = format!("v-{suffix}");
    let version_dir = versions_dir.join(&version_name);
    fs::create_dir_all(&version_dir).with_context(|| {
        format!(
            "failed to create index version dir {}",
            version_dir.display()
        )
    })?;

    if let Err(err) = build_fn(&version_dir) {
        let _ = fs::remove_dir_all(&version_dir);
        return Err(err);
    }

    let tmp_pointer = target_dir.join(format!(".tmp-active-{suffix}"));
    let pointer_path = target_dir.join(ACTIVE_POINTER_FILE_NAME);
    if let Err(err) = fs::write(&tmp_pointer, version_name.as_bytes()) {
        let _ = fs::remove_dir_all(&version_dir);
        return Err(err)
            .with_context(|| format!("failed to write temp pointer {}", tmp_pointer.display()));
    }
    if let Err(err) = fs::rename(&tmp_pointer, &pointer_path) {
        let _ = fs::remove_file(&tmp_pointer);
        let _ = fs::remove_dir_all(&version_dir);
        return Err(err).with_context(|| {
            format!(
                "failed to publish active index pointer {}",
                pointer_path.display()
            )
        });
    }

    cleanup_superseded_versions(&versions_dir, &version_name);
    Ok(version_dir)
}

/// Remove the oldest cached index subdirectories under `parent_dir`, keeping at most `keep`.
/// Best-effort: ignores I/O errors so pruning never breaks a search query.
pub fn prune_old_indexes(parent_dir: &Path, keep: usize) {
    let Ok(read_dir) = fs::read_dir(parent_dir) else {
        return;
    };

    let mut dirs: Vec<(SystemTime, PathBuf)> = read_dir
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let file_name = entry.file_name();
            let name = file_name.to_str()?;
            if name.starts_with('.') {
                return None;
            }
            let meta = entry.metadata().ok()?;
            if !meta.is_dir() {
                return None;
            }
            let modified = meta.modified().unwrap_or(UNIX_EPOCH);
            Some((modified, entry.path()))
        })
        .collect();

    if dirs.len() <= keep {
        return;
    }

    dirs.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, stale_path) in dirs.into_iter().skip(keep) {
        let _ = fs::remove_dir_all(stale_path);
    }
}

// ---------------------------------------------------------------------------
// RuleSearchIndex
// ---------------------------------------------------------------------------

struct RuleFields {
    name: Field,
    name_tokens: Field,
    name_lower: Field,
    source: Field,
    help: Field,
    hashtags: Field,
    is_internal: Field,
    phase: Field,
}

impl RuleFields {
    fn from_schema(schema: &Schema) -> anyhow::Result<Self> {
        Ok(Self {
            name: schema.get_field("name")?,
            name_tokens: schema.get_field("name_tokens")?,
            name_lower: schema.get_field("name_lower")?,
            source: schema.get_field("source")?,
            help: schema.get_field("help")?,
            hashtags: schema.get_field("hashtags")?,
            is_internal: schema.get_field("is_internal")?,
            phase: schema.get_field("phase")?,
        })
    }
}

pub struct RuleSearchIndex {
    reader: IndexReader,
    fields: RuleFields,
}

impl RuleSearchIndex {
    pub fn schema() -> Schema {
        let mut builder = Schema::builder();
        builder.add_text_field("name", STRING | STORED);
        builder.add_text_field("name_tokens", spaces_code_text_options(false));
        builder.add_text_field("name_lower", STRING | STORED);
        builder.add_text_field("source", STORED);
        builder.add_text_field("help", spaces_code_text_options(true));
        builder.add_text_field("hashtags", STRING);
        builder.add_u64_field("is_internal", FAST | STORED);
        builder.add_text_field("phase", STRING | STORED);
        builder.build()
    }

    fn from_index(index: Index) -> anyhow::Result<Self> {
        register_analyzers(&index)?;
        let fields = RuleFields::from_schema(&index.schema())?;
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .context("failed to create RuleSearchIndex reader")?;
        Ok(Self { reader, fields })
    }

    fn populate_index(index: &Index, rules: &[RuleDocument]) -> anyhow::Result<()> {
        register_analyzers(index)?;
        let fields = RuleFields::from_schema(&index.schema())?;
        let mut writer = index
            .writer(INDEX_WRITER_HEAP_BYTES)
            .context("failed to create RuleSearchIndex writer")?;

        for rule in rules {
            let mut doc = TantivyDocument::default();
            doc.add_text(fields.name, &rule.name);
            doc.add_text(fields.name_tokens, &rule.name);
            doc.add_text(fields.name_lower, rule.name.to_lowercase());
            doc.add_text(fields.source, &rule.source);
            doc.add_text(fields.help, &rule.help);

            let tags = help_hashtags(&rule.help);
            let mut is_internal = false;
            let mut seen_tags = HashSet::new();
            for tag in tags {
                let tag_lower = tag.to_ascii_lowercase();
                if tag_lower == "internal" {
                    is_internal = true;
                }
                if seen_tags.insert(tag_lower.clone()) {
                    doc.add_text(fields.hashtags, tag_lower);
                }
            }
            doc.add_u64(fields.is_internal, u64::from(is_internal));
            doc.add_text(fields.phase, rule.phase.as_str());
            writer.add_document(doc)?;
        }

        writer
            .commit()
            .context("failed to commit RuleSearchIndex")?;
        Ok(())
    }

    /// Build a `RuleSearchIndex` in RAM (useful for unit tests and read-only fallbacks).
    pub fn build_in_ram(rules: &[RuleDocument]) -> anyhow::Result<Self> {
        let index = Index::create_in_ram(Self::schema());
        Self::populate_index(&index, rules)?;
        Self::from_index(index)
    }

    /// Build a `RuleSearchIndex` on disk atomically and reopen it.
    pub fn build_atomic(dir: &Path, rules: &[RuleDocument], digest: &str) -> anyhow::Result<Self> {
        let schema = Self::schema();
        let version_dir = write_index_atomically(dir, |tmp_dir| {
            let index = Index::create_in_dir(tmp_dir, schema.clone())
                .with_context(|| format!("failed to create index in {}", tmp_dir.display()))?;
            Self::populate_index(&index, rules)?;
            write_meta(
                tmp_dir,
                &SearchIndexMeta {
                    schema_version: SEARCH_INDEX_SCHEMA_VERSION,
                    digest: digest.to_string(),
                    doc_count: rules.len(),
                },
            )?;
            Ok(())
        })?;
        let index = Index::open_in_dir(&version_dir).with_context(|| {
            format!(
                "failed to open RuleSearchIndex at {}",
                version_dir.display()
            )
        })?;
        Self::from_index(index)
    }

    /// Open an existing `RuleSearchIndex` if `meta.json` exists and matches both
    /// `SEARCH_INDEX_SCHEMA_VERSION` and `expected_digest`. Returns `Ok(None)` if
    /// missing, stale, or corrupt so callers can rebuild lazily.
    pub fn open_if_fresh(dir: &Path, expected_digest: &str) -> anyhow::Result<Option<Self>> {
        let active_dir = resolve_active_index_dir(dir);
        let Some(meta) = read_meta(&active_dir) else {
            return Ok(None);
        };
        if meta.schema_version != SEARCH_INDEX_SCHEMA_VERSION || meta.digest != expected_digest {
            return Ok(None);
        }
        match Index::open_in_dir(&active_dir).and_then(|idx| {
            Self::from_index(idx).map_err(|e| tantivy::TantivyError::SystemError(e.to_string()))
        }) {
            Ok(idx) => Ok(Some(idx)),
            Err(_) => Ok(None),
        }
    }

    /// Query workspace rules. Returns results ordered **least relevant to most relevant**
    /// (matching `spaces query search` terminal output).
    pub fn search(&self, options: &RuleSearchOptions<'_>) -> anyhow::Result<Vec<RuleSearchHit>> {
        let searcher = self.reader.searcher();
        let classified = classify_query_terms(options.query_terms);
        let internal_requested = classified
            .search_terms
            .iter()
            .any(|term| keyword_matches_hashtag(term, "internal"));

        let mut must_clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();

        if !options.include_checkout {
            let run_term = Term::from_field_text(self.fields.phase, RulePhase::Run.as_str());
            must_clauses.push((
                Occur::Must,
                Box::new(TermQuery::new(run_term, IndexRecordOption::Basic)),
            ));
        }

        for prefix in &classified.prefix_filters {
            let pattern = format!("{}.*", escape_regex_literal(prefix));
            let regex = RegexQuery::from_pattern(&pattern, self.fields.name_lower)
                .with_context(|| format!("invalid prefix filter regex for {prefix}"))?;
            must_clauses.push((Occur::Must, Box::new(regex)));
        }

        for path_filter in &classified.path_filters {
            let pattern = format!(".*{}.*", escape_regex_literal(path_filter));
            let regex = RegexQuery::from_pattern(&pattern, self.fields.name_lower)
                .with_context(|| format!("invalid path filter regex for {path_filter}"))?;
            must_clauses.push((Occur::Must, Box::new(regex)));
        }

        let term_fields = [
            (self.fields.name_tokens, RULE_NAME_BOOST),
            (self.fields.help, RULE_HELP_BOOST),
        ];

        if classified.search_terms.is_empty() {
            must_clauses.push((Occur::Must, Box::new(AllQuery)));
        } else {
            let mut should_clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
            for term in &classified.search_terms {
                if let Some(q) =
                    build_term_query(term, &term_fields, &[], &[], Some(self.fields.hashtags))
                {
                    should_clauses.push((Occur::Should, q));
                }
            }
            if should_clauses.is_empty() {
                return Ok(Vec::new());
            }
            must_clauses.push((Occur::Must, Box::new(BooleanQuery::new(should_clauses))));
        }

        let query = BooleanQuery::new(must_clauses);
        let limit = options.limit;
        let fetch_limit = if limit == 0 {
            searcher.num_docs().max(1) as usize
        } else {
            (limit.saturating_mul(8)).max(64)
        };

        // Apply `#internal` penalty during collection via the `is_internal` FAST field
        // so high-scoring internal docs never crowd out public docs before top-K pruning.
        let top_docs = if internal_requested {
            searcher.search(&query, &TopDocs::with_limit(fetch_limit).order_by_score())?
        } else {
            searcher.search(
                &query,
                &TopDocs::with_limit(fetch_limit).tweak_score(move |segment_reader| {
                    let fast = segment_reader.fast_fields().u64("is_internal").ok();
                    move |doc, original_score| {
                        let is_internal =
                            fast.as_ref().and_then(|col| col.first(doc)).unwrap_or(0) != 0;
                        if is_internal {
                            original_score * INTERNAL_SCORE_FACTOR
                        } else {
                            original_score
                        }
                    }
                }),
            )?
        };

        let mut hits = Vec::with_capacity(top_docs.len());
        for (score, doc_addr) in top_docs {
            let doc: TantivyDocument = searcher.doc(doc_addr)?;
            let name = doc
                .get_first(self.fields.name)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let source = doc
                .get_first(self.fields.source)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let help = doc
                .get_first(self.fields.help)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let phase = doc
                .get_first(self.fields.phase)
                .and_then(|v| v.as_str())
                .map(RulePhase::from_str)
                .unwrap_or(RulePhase::Run);

            hits.push(RuleSearchHit {
                name,
                source,
                help,
                phase,
                score,
            });
        }

        // Sort descending by score, tie-break deterministically by name ascending.
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.name.cmp(&b.name))
        });

        if limit > 0 {
            hits.truncate(limit);
        }

        // Reverse so output is least relevant -> most relevant (best match at bottom).
        hits.reverse();
        Ok(hits)
    }

    pub fn doc_count(&self) -> u64 {
        self.reader.searcher().num_docs()
    }
}

// ---------------------------------------------------------------------------
// WorkflowSearchIndex
// ---------------------------------------------------------------------------

struct WorkflowFields {
    name: Field,
    kind: Field,
    workflow: Field,
    script: Field,
    url: Field,
    rev: Field,
    rule_name: Field,
    clone_mode: Field,
    no_dissociate: Field,
    help: Field,
    hashtags: Field,
    is_internal: Field,
    env: Field,
    store: Field,
    new_branch: Field,
}

impl WorkflowFields {
    fn from_schema(schema: &Schema) -> anyhow::Result<Self> {
        Ok(Self {
            name: schema.get_field("name")?,
            kind: schema.get_field("kind")?,
            workflow: schema.get_field("workflow")?,
            script: schema.get_field("script")?,
            url: schema.get_field("url")?,
            rev: schema.get_field("rev")?,
            rule_name: schema.get_field("rule_name")?,
            clone_mode: schema.get_field("clone_mode")?,
            no_dissociate: schema.get_field("no_dissociate")?,
            help: schema.get_field("help")?,
            hashtags: schema.get_field("hashtags")?,
            is_internal: schema.get_field("is_internal")?,
            env: schema.get_field("env")?,
            store: schema.get_field("store")?,
            new_branch: schema.get_field("new_branch")?,
        })
    }
}

pub struct WorkflowSearchIndex {
    reader: IndexReader,
    fields: WorkflowFields,
}

impl WorkflowSearchIndex {
    pub fn schema() -> Schema {
        let mut builder = Schema::builder();
        builder.add_text_field("name", spaces_code_text_options(true));
        builder.add_text_field("kind", STRING | STORED);
        builder.add_text_field("workflow", spaces_code_text_options(false));
        builder.add_text_field("script", spaces_code_text_options(false));
        builder.add_text_field("url", spaces_code_text_options(false));
        builder.add_text_field("rev", STRING);
        builder.add_text_field("rule_name", spaces_code_text_options(false));
        builder.add_text_field("clone_mode", STRING);
        builder.add_text_field("no_dissociate", spaces_code_text_options(false));
        builder.add_text_field("help", spaces_code_text_options(false));
        builder.add_text_field("hashtags", STRING);
        builder.add_u64_field("is_internal", FAST | STORED);
        builder.add_text_field("env", spaces_code_text_options(false));
        builder.add_text_field("store", spaces_code_text_options(false));
        builder.add_text_field("new_branch", spaces_code_text_options(false));
        builder.build()
    }

    fn from_index(index: Index) -> anyhow::Result<Self> {
        register_analyzers(&index)?;
        let fields = WorkflowFields::from_schema(&index.schema())?;
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .context("failed to create WorkflowSearchIndex reader")?;
        Ok(Self { reader, fields })
    }

    fn populate_index(index: &Index, entries: &[WorkflowDocument]) -> anyhow::Result<()> {
        register_analyzers(index)?;
        let fields = WorkflowFields::from_schema(&index.schema())?;
        let mut writer = index
            .writer(INDEX_WRITER_HEAP_BYTES)
            .context("failed to create WorkflowSearchIndex writer")?;

        for entry in entries {
            let mut doc = TantivyDocument::default();
            doc.add_text(fields.name, &entry.name);
            doc.add_text(fields.kind, entry.kind.to_lowercase());
            if let Some(workflow) = &entry.workflow {
                doc.add_text(fields.workflow, workflow);
            }
            for line in &entry.script {
                doc.add_text(fields.script, line);
            }
            if let Some(url) = &entry.url {
                doc.add_text(fields.url, url);
            }
            if let Some(rev) = &entry.rev {
                doc.add_text(fields.rev, rev.to_lowercase());
            }
            if let Some(rule_name) = &entry.rule_name {
                doc.add_text(fields.rule_name, rule_name);
            }
            if let Some(clone_mode) = &entry.clone_mode {
                doc.add_text(fields.clone_mode, clone_mode.to_lowercase());
            }
            if let Some(no_dissociate) = entry.no_dissociate {
                doc.add_text(
                    fields.no_dissociate,
                    format!("no-dissociate={no_dissociate}"),
                );
            }
            let mut is_internal = false;
            if let Some(help) = &entry.help {
                doc.add_text(fields.help, help);
                let mut seen_tags = HashSet::new();
                for tag in help_hashtags(help) {
                    let tag_lower = tag.to_ascii_lowercase();
                    if tag_lower == "internal" {
                        is_internal = true;
                    }
                    if seen_tags.insert(tag_lower.clone()) {
                        doc.add_text(fields.hashtags, tag_lower);
                    }
                }
            }
            doc.add_u64(fields.is_internal, u64::from(is_internal));
            for env_entry in &entry.env {
                doc.add_text(fields.env, env_entry);
            }
            for (k, v) in &entry.store {
                doc.add_text(fields.store, format!("{k}={v}"));
            }
            for branch in &entry.new_branch {
                doc.add_text(fields.new_branch, branch);
            }
            writer.add_document(doc)?;
        }

        writer
            .commit()
            .context("failed to commit WorkflowSearchIndex")?;
        Ok(())
    }

    /// Build a `WorkflowSearchIndex` in RAM.
    pub fn build_in_ram(entries: &[WorkflowDocument]) -> anyhow::Result<Self> {
        let index = Index::create_in_ram(Self::schema());
        Self::populate_index(&index, entries)?;
        Self::from_index(index)
    }

    /// Build a `WorkflowSearchIndex` on disk atomically and reopen it.
    pub fn build_atomic(
        dir: &Path,
        entries: &[WorkflowDocument],
        digest: &str,
    ) -> anyhow::Result<Self> {
        let schema = Self::schema();
        let version_dir = write_index_atomically(dir, |tmp_dir| {
            let index = Index::create_in_dir(tmp_dir, schema.clone())
                .with_context(|| format!("failed to create index in {}", tmp_dir.display()))?;
            Self::populate_index(&index, entries)?;
            write_meta(
                tmp_dir,
                &SearchIndexMeta {
                    schema_version: SEARCH_INDEX_SCHEMA_VERSION,
                    digest: digest.to_string(),
                    doc_count: entries.len(),
                },
            )?;
            Ok(())
        })?;
        let index = Index::open_in_dir(&version_dir).with_context(|| {
            format!(
                "failed to open WorkflowSearchIndex at {}",
                version_dir.display()
            )
        })?;
        Self::from_index(index)
    }

    /// Open an existing `WorkflowSearchIndex` if `meta.json` matches version & digest.
    pub fn open_if_fresh(dir: &Path, expected_digest: &str) -> anyhow::Result<Option<Self>> {
        let active_dir = resolve_active_index_dir(dir);
        let Some(meta) = read_meta(&active_dir) else {
            return Ok(None);
        };
        if meta.schema_version != SEARCH_INDEX_SCHEMA_VERSION || meta.digest != expected_digest {
            return Ok(None);
        }
        match Index::open_in_dir(&active_dir).and_then(|idx| {
            Self::from_index(idx).map_err(|e| tantivy::TantivyError::SystemError(e.to_string()))
        }) {
            Ok(idx) => Ok(Some(idx)),
            Err(_) => Ok(None),
        }
    }

    /// Open a cached on-disk index when fresh, otherwise build it atomically.
    /// Falls back to an in-RAM index when `dir` is `None` or disk persistence fails.
    pub fn open_or_build(
        dir: Option<&Path>,
        entries: &[WorkflowDocument],
        digest: &str,
    ) -> anyhow::Result<Self> {
        if let Some(target_dir) = dir {
            if let Ok(Some(existing)) = Self::open_if_fresh(target_dir, digest) {
                return Ok(existing);
            }
            if let Ok(built) = Self::build_atomic(target_dir, entries, digest) {
                return Ok(built);
            }
        }
        Self::build_in_ram(entries)
    }

    /// Query workflow/checkout entries. Returns results ordered **least relevant to most relevant**.
    pub fn search(
        &self,
        query_terms: &[&str],
        limit: usize,
    ) -> anyhow::Result<Vec<WorkflowSearchHit>> {
        let searcher = self.reader.searcher();
        let text_fields = [
            (self.fields.name, WORKFLOW_NAME_BOOST),
            (self.fields.workflow, WORKFLOW_TARGET_BOOST),
            (self.fields.rule_name, WORKFLOW_TARGET_BOOST),
            (self.fields.url, WORKFLOW_URL_BOOST),
            (self.fields.help, WORKFLOW_TEXT_BOOST),
            (self.fields.no_dissociate, WORKFLOW_TEXT_BOOST),
            (self.fields.script, WORKFLOW_TEXT_BOOST),
            (self.fields.env, WORKFLOW_TEXT_BOOST),
            (self.fields.store, WORKFLOW_TEXT_BOOST),
            (self.fields.new_branch, WORKFLOW_TEXT_BOOST),
        ];
        let string_fields = [
            (self.fields.kind, WORKFLOW_TEXT_BOOST),
            (self.fields.rev, WORKFLOW_TEXT_BOOST),
            (self.fields.clone_mode, WORKFLOW_CLONE_MODE_BOOST),
        ];
        let substring_string_fields =
            [(self.fields.rev, WORKFLOW_TEXT_BOOST * PREFIX_BOOST_FACTOR)];

        let active_terms: Vec<&str> = query_terms
            .iter()
            .copied()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect();

        let internal_requested = active_terms
            .iter()
            .any(|term| keyword_matches_hashtag(term, "internal"));

        let query: Box<dyn Query> = if active_terms.is_empty() {
            Box::new(AllQuery)
        } else {
            let mut should_clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
            for term in active_terms {
                if let Some(q) = build_term_query(
                    term,
                    &text_fields,
                    &string_fields,
                    &substring_string_fields,
                    Some(self.fields.hashtags),
                ) {
                    should_clauses.push((Occur::Should, q));
                }
            }
            if should_clauses.is_empty() {
                return Ok(Vec::new());
            }
            Box::new(BooleanQuery::new(should_clauses))
        };

        let fetch_limit = if limit == 0 {
            searcher.num_docs().max(1) as usize
        } else {
            (limit.saturating_mul(8)).max(64)
        };
        let top_docs = if internal_requested {
            searcher.search(&*query, &TopDocs::with_limit(fetch_limit).order_by_score())?
        } else {
            searcher.search(
                &*query,
                &TopDocs::with_limit(fetch_limit).tweak_score(move |segment_reader| {
                    let fast = segment_reader.fast_fields().u64("is_internal").ok();
                    move |doc, original_score| {
                        let is_internal =
                            fast.as_ref().and_then(|col| col.first(doc)).unwrap_or(0) != 0;
                        if is_internal {
                            original_score * INTERNAL_SCORE_FACTOR
                        } else {
                            original_score
                        }
                    }
                }),
            )?
        };

        let mut hits = Vec::with_capacity(top_docs.len());
        for (score, doc_addr) in top_docs {
            let doc: TantivyDocument = searcher.doc(doc_addr)?;
            let name = doc
                .get_first(self.fields.name)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let kind = doc
                .get_first(self.fields.kind)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            hits.push(WorkflowSearchHit { name, kind, score });
        }

        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.name.cmp(&b.name))
        });

        if limit > 0 {
            hits.truncate(limit);
        }

        hits.reverse();
        Ok(hits)
    }

    pub fn doc_count(&self) -> u64 {
        self.reader.searcher().num_docs()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn rule(name: &str, help: &str, phase: RulePhase) -> RuleDocument {
        RuleDocument {
            name: name.to_string(),
            source: "spaces/spaces.star".to_string(),
            help: help.to_string(),
            phase,
        }
    }

    #[test]
    fn exact_match_ranks_above_help_only_match() {
        let rules = vec![
            rule("//spaces:other", "Runs the build pipeline", RulePhase::Run),
            rule("//spaces:build", "Compile workspace", RulePhase::Run),
        ];
        let index = RuleSearchIndex::build_in_ram(&rules).unwrap();
        let hits = index
            .search(&RuleSearchOptions {
                query_terms: &["build"],
                include_checkout: false,
                limit: 10,
            })
            .unwrap();

        assert_eq!(hits.len(), 2);
        // Results are least-relevant -> most-relevant, so best match is last.
        assert_eq!(hits.last().unwrap().name, "//spaces:build");
    }

    #[test]
    fn prefix_filter_double_slash_restricts_results() {
        let rules = vec![
            rule("//spaces:build", "Build spaces", RulePhase::Run),
            rule("//app:build", "Build app", RulePhase::Run),
        ];
        let index = RuleSearchIndex::build_in_ram(&rules).unwrap();
        let hits = index
            .search(&RuleSearchOptions {
                query_terms: &["//spaces", "build"],
                include_checkout: false,
                limit: 10,
            })
            .unwrap();

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "//spaces:build");
    }

    #[test]
    fn path_and_colon_filters_restrict_results() {
        let rules = vec![
            rule("//spaces/crates:build", "Build crate", RulePhase::Run),
            rule("//spaces:build", "Build root", RulePhase::Run),
            rule("//other:test", "Run test", RulePhase::Run),
        ];
        let index = RuleSearchIndex::build_in_ram(&rules).unwrap();

        let slash_hits = index
            .search(&RuleSearchOptions {
                query_terms: &["crates/"],
                include_checkout: false,
                limit: 10,
            })
            .unwrap();
        assert_eq!(slash_hits.len(), 0);

        let sub_hits = index
            .search(&RuleSearchOptions {
                query_terms: &["spaces/crates"],
                include_checkout: false,
                limit: 10,
            })
            .unwrap();
        assert_eq!(sub_hits.len(), 1);
        assert_eq!(sub_hits[0].name, "//spaces/crates:build");

        let colon_hits = index
            .search(&RuleSearchOptions {
                query_terms: &[":build"],
                include_checkout: false,
                limit: 10,
            })
            .unwrap();
        assert_eq!(colon_hits.len(), 2);
        assert!(colon_hits.iter().all(|h| h.name.contains(":build")));
    }

    #[test]
    fn fuzzy_typo_matches_expected_rule() {
        let rules = vec![
            rule("//spaces:build", "Build workspace", RulePhase::Run),
            rule("//spaces:format", "Format rust code", RulePhase::Run),
        ];
        let index = RuleSearchIndex::build_in_ram(&rules).unwrap();

        let hits = index
            .search(&RuleSearchOptions {
                query_terms: &["buid"],
                include_checkout: false,
                limit: 10,
            })
            .unwrap();
        assert!(!hits.is_empty());
        assert_eq!(hits.last().unwrap().name, "//spaces:build");
    }

    #[test]
    fn hashtag_boost_promotes_tagged_rule() {
        let rules = vec![
            rule("//pkg:task_plain", "Deploy process release", RulePhase::Run),
            rule(
                "//pkg:task_tagged",
                "Deploy process #release",
                RulePhase::Run,
            ),
        ];
        let index = RuleSearchIndex::build_in_ram(&rules).unwrap();
        let hits = index
            .search(&RuleSearchOptions {
                query_terms: &["release"],
                include_checkout: false,
                limit: 10,
            })
            .unwrap();

        assert_eq!(hits.len(), 2);
        assert_eq!(hits.last().unwrap().name, "//pkg:task_tagged");

        let hash_hits = index
            .search(&RuleSearchOptions {
                query_terms: &["#release"],
                include_checkout: false,
                limit: 10,
            })
            .unwrap();
        assert_eq!(hash_hits.last().unwrap().name, "//pkg:task_tagged");
    }

    #[test]
    fn internal_hashtag_is_demoted_unless_requested() {
        let rules = vec![
            rule("//pkg:build", "Build tool", RulePhase::Run),
            rule(
                "//pkg:build_internal",
                "Build tool #internal",
                RulePhase::Run,
            ),
        ];
        let index = RuleSearchIndex::build_in_ram(&rules).unwrap();

        let normal_hits = index
            .search(&RuleSearchOptions {
                query_terms: &["build"],
                include_checkout: false,
                limit: 10,
            })
            .unwrap();
        assert_eq!(normal_hits.len(), 2);
        assert_eq!(normal_hits.last().unwrap().name, "//pkg:build");
        assert_eq!(normal_hits.first().unwrap().name, "//pkg:build_internal");

        let internal_hits = index
            .search(&RuleSearchOptions {
                query_terms: &["internal"],
                include_checkout: false,
                limit: 10,
            })
            .unwrap();
        assert_eq!(internal_hits.len(), 1);
        assert_eq!(internal_hits[0].name, "//pkg:build_internal");
    }

    #[test]
    fn multi_term_query_prefers_rule_matching_more_terms() {
        let rules = vec![
            rule("//pkg:build_only", "Compile project", RulePhase::Run),
            rule(
                "//pkg:build_and_test",
                "Compile and run unit test suite",
                RulePhase::Run,
            ),
            rule("//pkg:format", "Format source files", RulePhase::Run),
        ];
        let index = RuleSearchIndex::build_in_ram(&rules).unwrap();

        let hits = index
            .search(&RuleSearchOptions {
                query_terms: &["build", "test"],
                include_checkout: false,
                limit: 10,
            })
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits.last().unwrap().name, "//pkg:build_and_test");
    }

    #[test]
    fn checkout_phase_is_filtered_unless_included() {
        let rules = vec![
            rule("//spaces:build", "Run build", RulePhase::Run),
            rule(
                "//spaces/1.checkout:build_tool",
                "Checkout tool",
                RulePhase::Checkout,
            ),
        ];
        let index = RuleSearchIndex::build_in_ram(&rules).unwrap();

        let run_only = index
            .search(&RuleSearchOptions {
                query_terms: &["build"],
                include_checkout: false,
                limit: 10,
            })
            .unwrap();
        assert_eq!(run_only.len(), 1);
        assert_eq!(run_only[0].name, "//spaces:build");

        let with_checkout = index
            .search(&RuleSearchOptions {
                query_terms: &["build"],
                include_checkout: true,
                limit: 10,
            })
            .unwrap();
        assert_eq!(with_checkout.len(), 2);
    }

    #[test]
    fn rule_index_atomic_build_and_freshness_check() {
        let tmp = TempDir::new().unwrap();
        let idx_dir = tmp.path().join("rules");
        let rules = vec![rule("//spaces:check", "Run cargo check", RulePhase::Run)];

        assert!(
            RuleSearchIndex::open_if_fresh(&idx_dir, "digest-1")
                .unwrap()
                .is_none()
        );

        let built = RuleSearchIndex::build_atomic(&idx_dir, &rules, "digest-1").unwrap();
        assert_eq!(built.doc_count(), 1);

        let reopened = RuleSearchIndex::open_if_fresh(&idx_dir, "digest-1")
            .unwrap()
            .expect("expected fresh index");
        let hits = reopened
            .search(&RuleSearchOptions {
                query_terms: &["check"],
                include_checkout: false,
                limit: 5,
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "//spaces:check");

        // Stale digest returns None.
        assert!(
            RuleSearchIndex::open_if_fresh(&idx_dir, "digest-2")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn workflow_index_open_or_build_and_search() {
        let tmp = TempDir::new().unwrap();
        let idx_dir = tmp.path().join("workflows");
        let entries = vec![
            WorkflowDocument {
                name: "spaces".to_string(),
                kind: "Repo".to_string(),
                url: Some("https://github.com/work-spaces/spaces".to_string()),
                no_dissociate: Some(true),
                help: Some("Spaces CLI tool".to_string()),
                ..Default::default()
            },
            WorkflowDocument {
                name: "release-pipeline".to_string(),
                kind: "Workflow".to_string(),
                workflow: Some("release".to_string()),
                script: vec!["cargo build --release".to_string()],
                help: Some("Build and publish packages".to_string()),
                ..Default::default()
            },
        ];

        let idx = WorkflowSearchIndex::open_or_build(Some(&idx_dir), &entries, "hash-abc").unwrap();
        assert_eq!(idx.doc_count(), 2);

        let hits = idx.search(&["release"], 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "release-pipeline");

        let no_dissociate_hits = idx.search(&["no-dissociate"], 10).unwrap();
        assert_eq!(no_dissociate_hits.len(), 1);
        assert_eq!(no_dissociate_hits[0].name, "spaces");

        // Fuzzy typo on workflow help/name.
        let fuzzy_hits = idx.search(&["packges"], 10).unwrap();
        assert_eq!(fuzzy_hits.len(), 1);
        assert_eq!(fuzzy_hits[0].name, "release-pipeline");

        // RAM fallback works too.
        let ram_idx = WorkflowSearchIndex::open_or_build(None, &entries, "hash-ram").unwrap();
        let ram_hits = ram_idx.search(&["spaces"], 10).unwrap();
        assert_eq!(ram_hits.len(), 1);
        assert_eq!(ram_hits[0].name, "spaces");
    }

    #[test]
    fn workflow_hashtag_boost_and_internal_demotion() {
        let entries = vec![
            WorkflowDocument {
                name: "deploy-plain".to_string(),
                kind: "Workflow".to_string(),
                help: Some("Deploy service release".to_string()),
                ..Default::default()
            },
            WorkflowDocument {
                name: "deploy-tagged".to_string(),
                kind: "Workflow".to_string(),
                help: Some("Deploy service #release".to_string()),
                ..Default::default()
            },
            WorkflowDocument {
                name: "deploy-internal".to_string(),
                kind: "Workflow".to_string(),
                help: Some("Deploy service #release #internal".to_string()),
                ..Default::default()
            },
        ];

        let idx = WorkflowSearchIndex::build_in_ram(&entries).unwrap();

        let release_hits = idx.search(&["release"], 10).unwrap();
        assert_eq!(release_hits.len(), 3);
        assert_eq!(release_hits.last().unwrap().name, "deploy-tagged");
        assert_eq!(release_hits.first().unwrap().name, "deploy-internal");

        let hash_hits = idx.search(&["#release"], 10).unwrap();
        assert_eq!(hash_hits.last().unwrap().name, "deploy-tagged");

        let internal_hits = idx.search(&["internal"], 10).unwrap();
        assert_eq!(internal_hits.len(), 1);
        assert_eq!(internal_hits[0].name, "deploy-internal");
    }

    #[test]
    fn unicode_tokens_are_indexed_and_searchable() {
        let rules = vec![
            rule("//app:deploy", "部署服务到生产环境", RulePhase::Run),
            rule("//app:cafe", "Déploiement café", RulePhase::Run),
        ];
        let idx = RuleSearchIndex::build_in_ram(&rules).unwrap();

        let cjk_hits = idx
            .search(&RuleSearchOptions {
                query_terms: &["部署"],
                include_checkout: false,
                limit: 10,
            })
            .unwrap();
        assert_eq!(cjk_hits.len(), 1);
        assert_eq!(cjk_hits[0].name, "//app:deploy");

        let accented_hits = idx
            .search(&RuleSearchOptions {
                query_terms: &["café"],
                include_checkout: false,
                limit: 10,
            })
            .unwrap();
        assert_eq!(accented_hits.len(), 1);
        assert_eq!(accented_hits[0].name, "//app:cafe");
    }

    #[test]
    fn internal_demotion_applies_before_limit_for_rules_and_workflows() {
        let mut rules = Vec::new();
        for i in 0..80 {
            rules.push(rule(
                &format!("//internal:deploy-{i:03}"),
                "Deploy service release #deploy #internal",
                RulePhase::Run,
            ));
        }
        rules.push(rule("//public:deploy", "Deploy service", RulePhase::Run));
        let rule_idx = RuleSearchIndex::build_in_ram(&rules).unwrap();
        let rule_hits = rule_idx
            .search(&RuleSearchOptions {
                query_terms: &["deploy"],
                include_checkout: false,
                limit: 1,
            })
            .unwrap();
        assert_eq!(rule_hits.len(), 1);
        assert_eq!(rule_hits[0].name, "//public:deploy");

        let mut workflows = Vec::new();
        for i in 0..80 {
            workflows.push(WorkflowDocument {
                name: format!("internal-deploy-{i:03}"),
                kind: "Workflow".to_string(),
                help: Some("Deploy service #deploy #internal".to_string()),
                ..Default::default()
            });
        }
        workflows.push(WorkflowDocument {
            name: "public-deploy".to_string(),
            kind: "Workflow".to_string(),
            help: Some("Deploy service".to_string()),
            ..Default::default()
        });
        let wf_idx = WorkflowSearchIndex::build_in_ram(&workflows).unwrap();
        let wf_hits = wf_idx.search(&["deploy"], 1).unwrap();
        assert_eq!(wf_hits.len(), 1);
        assert_eq!(wf_hits[0].name, "public-deploy");
    }

    #[test]
    fn workflow_search_matches_abbreviated_revision_substring() {
        let full_sha = "abc1234deadbeef567890abcdef1234567890abc";
        let entries = vec![WorkflowDocument {
            name: "pinned-repo".to_string(),
            kind: "Repo".to_string(),
            rev: Some(full_sha.to_string()),
            ..Default::default()
        }];
        let idx = WorkflowSearchIndex::build_in_ram(&entries).unwrap();

        let prefix_hits = idx.search(&["abc1234"], 10).unwrap();
        assert_eq!(prefix_hits.len(), 1);
        assert_eq!(prefix_hits[0].name, "pinned-repo");

        let mid_hits = idx.search(&["deadbeef"], 10).unwrap();
        assert_eq!(mid_hits.len(), 1);
        assert_eq!(mid_hits[0].name, "pinned-repo");
    }

    #[test]
    fn concurrent_build_and_open_do_not_race() {
        let tmp = TempDir::new().unwrap();
        let idx_dir = tmp.path().join("shared_rules");
        let rules = vec![rule("//app:build", "Build project", RulePhase::Run)];

        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for i in 0..8 {
                let dir = idx_dir.clone();
                let rules_ref = &rules;
                handles.push(scope.spawn(move || {
                    let digest = "same-digest";
                    if i % 2 == 0 {
                        let built = RuleSearchIndex::build_atomic(&dir, rules_ref, digest)
                            .expect("concurrent build_atomic should succeed");
                        assert_eq!(built.doc_count(), 1);
                    } else if let Some(opened) = RuleSearchIndex::open_if_fresh(&dir, digest)
                        .expect("concurrent open_if_fresh should not error")
                    {
                        assert_eq!(opened.doc_count(), 1);
                    }
                }));
            }
            for h in handles {
                h.join().expect("thread should not panic");
            }
        });

        let reopened = RuleSearchIndex::open_if_fresh(&idx_dir, "same-digest")
            .unwrap()
            .expect("index should be readable after concurrent builds");
        assert_eq!(reopened.doc_count(), 1);
    }
}
