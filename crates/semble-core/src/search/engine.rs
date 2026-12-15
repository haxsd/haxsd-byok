//! Cached index lifecycle and semantic, lexical, and related-code queries.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};

use parking_lot::Mutex;

use crate::{
    embedding::{DefaultEmbedder, Embedder},
    index::{tokenize, Bm25Match, IndexRepository, LoadedIndex},
    source::{canonical_source_root, RemoteRepository, SourceReader},
    types::snippet,
    ContentType, Error, FindRelatedRequest, IndexStats, Result, SearchRequest, SearchResponse,
    SearchResult, SembleConfig,
};

use super::{
    rerank::{is_symbol_query, path_penalty, rerank, symbol_name},
    rrf,
};

const NATURAL_LANGUAGE_SEMANTIC_WEIGHT: f32 = 0.5;
const SYMBOL_SEMANTIC_WEIGHT: f32 = 0.3;
/// Weight of a name that shares words with the question, as one more ranked list.
const NAME_WEIGHT: f32 = 0.5;
/// How much of the question a name must account for to be answered before
/// anything the content says. Below it a shared word is only a hint.
const LEADING_NAME_SHARE: f32 = 0.15;

pub struct SearchEngine {
    config: SembleConfig,
    repository: IndexRepository,
}

static EMBEDDERS: LazyLock<Mutex<HashMap<PathBuf, Arc<DefaultEmbedder>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn default_embedder(cache_dir: &Path) -> Arc<DefaultEmbedder> {
    EMBEDDERS
        .lock()
        .entry(cache_dir.to_owned())
        .or_insert_with(|| Arc::new(DefaultEmbedder::new(cache_dir.to_owned())))
        .clone()
}

impl SearchEngine {
    pub fn load_default(config: SembleConfig) -> Result<Self> {
        let embedder = default_embedder(&config.cache_dir);
        embedder.load()?;
        Ok(Self::with_embedder(config, embedder))
    }

    pub fn load_default_with_client(
        config: SembleConfig,
        client: &reqwest::blocking::Client,
    ) -> Result<Self> {
        let embedder = default_embedder(&config.cache_dir);
        embedder.load_with_client(client)?;
        Ok(Self::with_embedder(config, embedder))
    }

    /// An unchanged index and exact symbol lookups can use the cache before model loading.
    pub fn with_default_model(config: SembleConfig) -> Self {
        let embedder = default_embedder(&config.cache_dir);
        Self::with_embedder(config, embedder)
    }

    pub fn with_embedder(config: SembleConfig, embedder: Arc<dyn Embedder>) -> Self {
        let repository = IndexRepository::new(config.clone(), embedder);
        Self { config, repository }
    }

    /// Opens a prepared index and incrementally refreshes changed source files.
    pub fn prepare(&self, repo: &Path, content: &[ContentType]) -> Result<IndexStats> {
        let (root, identity) = self.resolve_source(repo)?;
        let content = normalize_content(content);
        let index = self.repository.load_or_build(&root, &identity, &content)?;
        Ok(index_stats(&index))
    }

    /// Rescans source stamps and incrementally refreshes a prepared index.
    pub fn refresh(&self, repo: &Path, content: &[ContentType]) -> Result<IndexStats> {
        let (root, identity) = self.resolve_source(repo)?;
        let content = normalize_content(content);
        let index = self.repository.load_or_build(&root, &identity, &content)?;
        Ok(index_stats(&index))
    }

    pub fn search(&self, request: SearchRequest) -> Result<SearchResponse> {
        validate_query(&request.query, request.top_k)?;
        let (root, identity) = self.resolve_source(&request.repo)?;
        let content = normalize_content(&request.content);
        let index = self
            .repository
            .load_for_search(&root, &identity, &content)?;
        let reader = SourceReader {
            root: &root,
            max_bytes: self.config.max_file_bytes,
        };
        if let Some(locations) = index.declarations.get(request.query.trim()) {
            let results = locations
                .iter()
                .take(request.top_k)
                .map(|location| {
                    let file_path = &index.metadata.files[location.file].path;
                    let start = location.span.start;
                    let end = location.span.end;
                    Ok(SearchResult {
                        file_path: file_path.clone(),
                        start_line: start,
                        end_line: end,
                        score: 1.0,
                        content: source_span(
                            reader,
                            file_path,
                            start,
                            end,
                            request.max_snippet_lines,
                        )?,
                    })
                })
                .collect::<Result<_>>()?;
            return Ok(SearchResponse {
                query: request.query,
                results,
            });
        }
        if !request.query.contains(char::is_whitespace) {
            let exact = index
                .lexical
                .exact_symbol(&request.query, &index.chunks, request.top_k);
            if !exact.is_empty() {
                let anchors = exact
                    .iter()
                    .map(|hit| (hit.chunk, hit.line))
                    .collect::<HashMap<usize, usize>>();
                return response(
                    &request.query,
                    exact
                        .into_iter()
                        .map(|hit| (hit.chunk, hit.score))
                        .collect::<Vec<_>>(),
                    &anchors,
                    &index,
                    reader,
                    request.max_snippet_lines,
                );
            }
        }
        let query_vector = quantize_query(self.encode_query(&index, &request.query)?);
        let candidate_count = request.top_k.saturating_mul(5).max(request.top_k);
        let semantic = rank_semantic(
            &query_vector,
            &index.vectors,
            index.metadata.dimensions,
            candidate_count,
        );
        let lexical = index.bm25.search(&request.query, candidate_count);
        let lexical_ranking = lexical
            .iter()
            .map(|matched| matched.document)
            .collect::<Vec<_>>();
        let symbol_query = is_symbol_query(&request.query);
        let semantic_weight = if symbol_query {
            SYMBOL_SEMANTIC_WEIGHT
        } else {
            NATURAL_LANGUAGE_SEMANTIC_WEIGHT
        };
        let verbatim = if symbol_query {
            index
                .bm25
                .search_identifier(symbol_name(&request.query), candidate_count)
                .iter()
                .map(|matched| matched.document)
                .collect()
        } else {
            Vec::new()
        };
        let mut fused = if verbatim.is_empty() {
            rrf::fuse(&semantic, &lexical_ranking, semantic_weight)
        } else {
            rrf::fuse(&[], &verbatim, 0.0)
        };
        let literal_query = is_literal_query(&request.query);
        if !symbol_query && !literal_query {
            let declarations = fused
                .iter()
                .filter_map(|(&chunk, &score)| {
                    index.function_anchors[chunk].map(|declaration| (chunk, declaration, score))
                })
                .collect::<Vec<_>>();
            for (chunk, declaration, score) in declarations {
                // An attached comment describes the implementation; unlike a body chunk,
                // it cannot itself show the implementation in a returned snippet.
                if chunk < declaration {
                    fused.remove(&chunk);
                }
                let current = fused.entry(declaration).or_default();
                *current = current.max(score);
            }
        }
        let mut definitions = Vec::new();
        let mut anchors = HashMap::<usize, usize>::new();
        if !symbol_query {
            let inferred =
                index
                    .lexical
                    .inferred_symbols(&request.query, &index.chunks, request.top_k);
            let (leading, supporting): (Vec<_>, Vec<_>) =
                inferred.into_iter().partition(|symbol| {
                    symbol.share >= LEADING_NAME_SHARE
                        && (symbol.compound || fused.contains_key(&symbol.chunk))
                });
            anchors.extend(leading.iter().map(|symbol| (symbol.chunk, symbol.line)));
            definitions.extend(
                leading
                    .into_iter()
                    .map(|symbol| (symbol.chunk, symbol.score)),
            );
            for (rank, symbol) in supporting.into_iter().enumerate() {
                *fused.entry(symbol.chunk).or_default() += rrf::contribution(rank, NAME_WEIGHT);
            }
        }
        let strong_lexical = if symbol_query || !literal_query {
            Vec::new()
        } else {
            strong_lexical_matches(
                &lexical,
                &index.chunks,
                &request.query,
                reader,
                request.top_k.min(3),
            )?
        };
        let ranked = prioritize_evidence(
            strong_lexical,
            definitions,
            rerank(
                fused,
                &index.chunks,
                &index.function_anchors,
                &request.query,
                request.top_k,
            ),
            request.top_k,
        );
        response(
            &request.query,
            ranked,
            &anchors,
            &index,
            reader,
            request.max_snippet_lines,
        )
    }

    pub fn find_related(&self, request: FindRelatedRequest) -> Result<SearchResponse> {
        validate_top_k(request.top_k)?;
        if request.line == 0 {
            return Err(Error::InvalidRequest(
                "line must be greater than zero".into(),
            ));
        }
        let (root, identity) = self.resolve_source(&request.repo)?;
        let content = normalize_content(&request.content);
        let index = self
            .repository
            .load_for_search(&root, &identity, &content)?;
        let reader = SourceReader {
            root: &root,
            max_bytes: self.config.max_file_bytes,
        };
        let normalized = request.file_path.replace('\\', "/");
        let source = index
            .chunks
            .iter()
            .position(|chunk| {
                chunk.file_path == normalized
                    && chunk.start_line <= request.line
                    && request.line <= chunk.end_line
            })
            .ok_or_else(|| {
                Error::InvalidRequest(format!(
                    "no indexed chunk contains {}:{}",
                    request.file_path, request.line
                ))
            })?;
        let dimensions = index.metadata.dimensions;
        let source_start = source * dimensions;
        let source_vector = &index.vectors[source_start..source_start + dimensions];
        // Apply proximity before truncation: the first k+1 raw matches can all
        // be neighbours, leaving no cross-file evidence to promote afterwards.
        let scores = index
            .vectors
            .chunks_exact(dimensions)
            .enumerate()
            .map(|(position, vector)| {
                if position == source {
                    return f32::NEG_INFINITY;
                }
                let similarity = quantized_cosine(source_vector, vector);
                if position.abs_diff(source) <= 2 && index.chunks[position].file_path == normalized
                {
                    similarity - 0.1
                } else {
                    similarity
                }
            })
            .collect::<Vec<_>>();
        let ranked = rank_scores(&scores, request.top_k.min(scores.len() - 1), false)
            .into_iter()
            .map(|i| (i, scores[i]))
            .collect();
        response(
            &format!("Chunks related to {}:{}", request.file_path, request.line),
            ranked,
            &HashMap::new(),
            &index,
            reader,
            request.max_snippet_lines,
        )
    }

    fn resolve_source(&self, source: &Path) -> Result<(PathBuf, String)> {
        let value = source.to_string_lossy();
        if value.starts_with("https://") || value.starts_with("http://") {
            let remote = RemoteRepository::acquire(&value, &self.config.cache_dir)?;
            Ok((canonical_source_root(&remote.path)?, remote.identity))
        } else {
            let root = canonical_source_root(source)?;
            let identity = root.to_string_lossy().into_owned();
            Ok((root, identity))
        }
    }

    fn encode_query(&self, _index: &LoadedIndex, query: &str) -> Result<Vec<f32>> {
        self.repository
            .encode(&[query.to_owned()])
            .map(|mut values| values.remove(0))
    }
}

fn validate_query(query: &str, top_k: usize) -> Result<()> {
    if query.trim().is_empty() {
        return Err(Error::InvalidRequest("query must not be empty".into()));
    }
    validate_top_k(top_k)
}

fn validate_top_k(top_k: usize) -> Result<()> {
    if top_k == 0 || top_k > 100 {
        return Err(Error::InvalidRequest(
            "top_k must be between 1 and 100".into(),
        ));
    }
    Ok(())
}

fn index_stats(index: &LoadedIndex) -> IndexStats {
    IndexStats {
        file_count: index.metadata.files.len(),
        chunk_count: index.chunks.len(),
        source_bytes: index
            .metadata
            .files
            .iter()
            .map(|file| file.stamp.size)
            .sum(),
        dimensions: index.metadata.dimensions,
    }
}

fn strong_lexical_matches(
    lexical: &[Bm25Match],
    chunks: &[crate::Chunk],
    query: &str,
    reader: SourceReader<'_>,
    limit: usize,
) -> Result<Vec<(usize, f32)>> {
    let query_terms = tokenize(query).into_iter().collect::<HashSet<_>>();
    if query_terms.len() < 2 || lexical.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let top_score = lexical[0].score.max(f32::EPSILON);
    let mut files = HashMap::<String, String>::new();
    let mut strong = Vec::new();
    for matched in lexical {
        let score_ratio = matched.score / top_score;
        let phrase = if matched.coverage >= 0.5 {
            let content = indexed_chunk_text(&chunks[matched.document], reader, &mut files)?;
            if path_penalty(&chunks[matched.document].file_path) < 0.5
                || content.trim_start().starts_with("#[cfg(test)]")
            {
                continue;
            }
            contains_normalized_phrase(query, &content)
        } else {
            false
        };
        if !phrase && (matched.coverage < 0.8 || score_ratio < 0.7) {
            continue;
        }
        let strength = (score_ratio + matched.coverage + if phrase { 2.0 } else { 0.0 })
            * path_penalty(&chunks[matched.document].file_path);
        strong.push((matched.document, strength));
    }
    strong.sort_by(|left, right| {
        right
            .1
            .total_cmp(&left.1)
            .then_with(|| chunks[left.0].file_path.cmp(&chunks[right.0].file_path))
            .then_with(|| chunks[left.0].start_line.cmp(&chunks[right.0].start_line))
    });
    strong.truncate(limit);
    Ok(strong)
}

fn is_literal_query(query: &str) -> bool {
    let lower = query.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if [
        "not found",
        "permission denied",
        "access denied",
        "unauthorized",
        "forbidden",
        "invalid argument",
        "missing ",
        "failed to",
        "panic",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
        || lower
            .chars()
            .any(|character| matches!(character, '`' | '"' | '\'' | '{' | '}' | '='))
    {
        return true;
    }
    let terms = lower.split_whitespace().collect::<Vec<_>>();
    if !(2..=8).contains(&terms.len()) {
        return false;
    }
    let natural_connectors = [
        "a", "an", "and", "as", "at", "by", "for", "from", "how", "in", "into", "is", "of", "on",
        "the", "to", "using", "when", "where", "while", "with",
    ];
    let behavior_verbs = [
        "build",
        "call",
        "compile",
        "create",
        "define",
        "dispatch",
        "find",
        "handle",
        "hydrate",
        "implement",
        "load",
        "parse",
        "persist",
        "read",
        "record",
        "register",
        "render",
        "save",
        "schedule",
        "search",
        "send",
        "store",
        "update",
        "watch",
        "write",
    ];
    !terms.iter().any(|term| natural_connectors.contains(term))
        && !behavior_verbs.contains(&terms[0])
}

fn indexed_chunk_text(
    chunk: &crate::Chunk,
    reader: SourceReader<'_>,
    files: &mut HashMap<String, String>,
) -> Result<String> {
    if !chunk.content.is_empty() {
        return Ok(chunk.content.clone());
    }
    if !files.contains_key(&chunk.file_path) {
        let source = reader.text(&chunk.file_path)?;
        files.insert(chunk.file_path.clone(), source);
    }
    Ok(files[&chunk.file_path]
        .lines()
        .skip(chunk.start_line.saturating_sub(1))
        .take(chunk.end_line.saturating_sub(chunk.start_line) + 1)
        .collect::<Vec<_>>()
        .join("\n"))
}

fn contains_normalized_phrase(query: &str, content: &str) -> bool {
    let phrase = query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let source = content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    !phrase.is_empty() && source.contains(&phrase)
}

fn prioritize_evidence(
    strong_lexical: Vec<(usize, f32)>,
    definitions: Vec<(usize, f32)>,
    ranked: Vec<(usize, f32)>,
    top_k: usize,
) -> Vec<(usize, f32)> {
    let mut output = strong_lexical;
    for candidate in definitions.into_iter().chain(ranked) {
        if !output.iter().any(|existing| existing.0 == candidate.0) {
            output.push(candidate);
        }
    }
    output.truncate(top_k);
    output
}

fn normalize_content(content: &[ContentType]) -> Vec<ContentType> {
    let mut output = if content.is_empty() {
        crate::types::WORKSPACE_CONTENT.to_vec()
    } else {
        content.to_vec()
    };
    output.sort_by_key(|item| *item as u8);
    output.dedup();
    output
}

fn rank_semantic(query: &[i8], vectors: &[i8], dimensions: usize, limit: usize) -> Vec<usize> {
    let scores = vectors
        .chunks_exact(dimensions)
        .map(|vector| quantized_dot(query, vector))
        .collect::<Vec<_>>();
    rank_scores(&scores, limit, false)
}

fn rank_scores(scores: &[f32], limit: usize, exclude_zero: bool) -> Vec<usize> {
    let mut indices = (0..scores.len())
        .filter(|index| !exclude_zero || scores[*index] > 0.0)
        .collect::<Vec<_>>();
    let order = |left: &usize, right: &usize| {
        scores[*right]
            .total_cmp(&scores[*left])
            .then_with(|| left.cmp(right))
    };
    if limit < indices.len() {
        // Rank only the requested prefix; exact ties still use source order.
        indices.select_nth_unstable_by(limit, order);
        indices.truncate(limit);
    }
    indices.sort_unstable_by(order);
    indices
}

fn quantized_dot(left: &[i8], right: &[i8]) -> f32 {
    left.iter()
        .zip(right)
        .map(|(left, right)| i32::from(*left) * i32::from(*right))
        .sum::<i32>() as f32
}

fn quantized_cosine(left: &[i8], right: &[i8]) -> f32 {
    quantized_dot(left, right) / (127.0 * 127.0)
}

fn quantize_query(vector: Vec<f32>) -> Vec<i8> {
    vector
        .into_iter()
        .map(|value| (value.clamp(-1.0, 1.0) * 127.0).round() as i8)
        .collect()
}

fn response(
    query: &str,
    ranked: Vec<(usize, f32)>,
    anchors: &HashMap<usize, usize>,
    index: &LoadedIndex,
    reader: SourceReader<'_>,
    max_lines: Option<usize>,
) -> Result<SearchResponse> {
    Ok(SearchResponse {
        query: query.to_owned(),
        results: ranked
            .into_iter()
            .map(|(position, score)| {
                let chunk = &index.chunks[position];
                // A definition hit opens on the definition's own line, not the
                // chunk's first line, so the model sees the name it asked for.
                let anchor = anchors
                    .get(&position)
                    .copied()
                    .filter(|line| chunk.start_line <= *line && *line <= chunk.end_line);
                let (start_line, content) = match anchor {
                    Some(line) => (line, anchored_content(reader, chunk, line, max_lines)?),
                    None => (chunk.start_line, chunk_content(reader, chunk, max_lines)?),
                };
                Ok(SearchResult {
                    file_path: chunk.file_path.clone(),
                    start_line,
                    end_line: chunk.end_line,
                    score,
                    content,
                })
            })
            .collect::<Result<Vec<_>>>()?,
    })
}

fn anchored_content(
    reader: SourceReader<'_>,
    chunk: &crate::Chunk,
    anchor: usize,
    lines: Option<usize>,
) -> Result<Option<String>> {
    if lines == Some(0) {
        return Ok(None);
    }
    if !chunk.content.is_empty() {
        let skip = anchor.saturating_sub(chunk.start_line);
        let from_anchor = chunk
            .content
            .lines()
            .skip(skip)
            .collect::<Vec<_>>()
            .join("\n");
        return Ok(snippet(&from_anchor, lines));
    }
    source_span(reader, &chunk.file_path, anchor, chunk.end_line, lines)
}

fn chunk_content(
    reader: SourceReader<'_>,
    chunk: &crate::Chunk,
    lines: Option<usize>,
) -> Result<Option<String>> {
    if lines == Some(0) {
        return Ok(None);
    }
    if !chunk.content.is_empty() {
        return Ok(snippet(&chunk.content, lines));
    }
    source_span(
        reader,
        &chunk.file_path,
        chunk.start_line,
        chunk.end_line,
        lines,
    )
}

fn source_span(
    reader: SourceReader<'_>,
    path: &str,
    start: usize,
    end: usize,
    lines: Option<usize>,
) -> Result<Option<String>> {
    if lines == Some(0) {
        return Ok(None);
    }
    let source = reader.text(path)?;
    let available = end.saturating_sub(start) + 1;
    let limit = lines.unwrap_or(available).min(available);
    Ok(Some(
        source
            .lines()
            .skip(start.saturating_sub(1))
            .take(limit)
            .collect::<Vec<_>>()
            .join("\n"),
    ))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    struct KeywordEmbedder;

    impl Embedder for KeywordEmbedder {
        fn id(&self) -> &str {
            "keyword-v1"
        }
        fn dimensions(&self) -> usize {
            3
        }
        fn encode(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
            Ok(texts
                .iter()
                .map(|text| {
                    let text = text.to_ascii_lowercase();
                    let mut vector = vec![
                        usize::from(text.contains("auth")) as f32,
                        usize::from(text.contains("invoice")) as f32,
                        usize::from(text.contains("parse")) as f32,
                    ];
                    let norm = vector.iter().map(|value| value * value).sum::<f32>().sqrt();
                    if norm > 0.0 {
                        vector.iter_mut().for_each(|value| *value /= norm);
                    }
                    vector
                })
                .collect())
        }
    }

    fn fixture() -> (tempfile::TempDir, tempfile::TempDir, SearchEngine) {
        let source = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        fs::create_dir_all(source.path().join("src")).unwrap();
        fs::write(
            source.path().join("src/auth.rs"),
            "pub fn authenticate_request() {\n    verify_token();\n}\n",
        )
        .unwrap();
        fs::write(
            source.path().join("src/billing.rs"),
            "pub fn create_invoice() {\n    charge_customer();\n}\n",
        )
        .unwrap();
        let engine =
            SearchEngine::with_embedder(SembleConfig::new(cache.path()), Arc::new(KeywordEmbedder));
        (source, cache, engine)
    }

    #[test]
    #[ignore = "repeatable local and cold-index timing fixture"]
    fn dense_definition_timings() {
        let (source, cache, _) = fixture();
        let body = (0..3000)
            .map(|n| format!("const field_{n} = {n};\nfunction task_{n}() {{}}\n"))
            .collect::<String>();
        fs::write(source.path().join("dense.js"), &body).unwrap();
        let chunk = crate::Chunk {
            file_path: "dense.js".into(),
            start_line: 1,
            end_line: 6000,
            language: None,
            content: body,
        };
        let now = std::time::Instant::now();
        let defs = crate::index::extract_definitions(&[chunk]);
        let local = now.elapsed();
        assert_eq!(defs.len(), 6000);
        assert_eq!(defs[2999].line, 6000);
        assert_eq!(defs[5999].line, 5999);
        let mut config = SembleConfig::new(cache.path());
        config.desired_chunk_bytes = 200_000;
        let engine = SearchEngine::with_embedder(config, Arc::new(KeywordEmbedder));
        let now = std::time::Instant::now();
        engine.refresh(source.path(), &[]).unwrap();
        let results = engine
            .search(SearchRequest::new("task_2999", source.path()))
            .unwrap();
        assert!(!results.results.is_empty());
        eprintln!(
            "definition extraction: {local:?}; cold index + search: {:?}",
            now.elapsed()
        );
    }

    #[test]
    fn related_rejects_excessive_result_counts_before_opening_the_index() {
        let (source, _cache, engine) = fixture();
        for top_k in [101, usize::MAX] {
            let result = engine.find_related(FindRelatedRequest {
                repo: source.path().into(),
                file_path: "src/auth.rs".into(),
                line: 1,
                top_k,
                max_snippet_lines: Some(1),
                content: vec![],
            });
            assert!(
                matches!(result, Err(Error::InvalidRequest(message)) if message.contains("top_k"))
            );
        }
    }

    #[test]
    fn chinese_comment_matches_without_a_chinese_embedding_signal() {
        let (source, _cache, engine) = fixture();
        fs::write(
            source.path().join("z.rs"),
            "// 保留未完成检查点\nfn z() {}\n",
        )
        .unwrap();
        let mut request = SearchRequest::new("检查点", source.path());
        request.top_k = 1;
        let hits = engine.search(request).unwrap().results;
        assert_eq!(hits[0].file_path, "z.rs");
        assert!(hits[0].content.as_deref().unwrap().contains("检查点"));
    }

    #[test]
    fn fenced_document_examples_do_not_claim_code_symbol_definitions() {
        let (source, _cache, engine) = fixture();
        fs::write(
            source.path().join("aardvark.md"),
            "```rust\nfn aardvark() {}\n```\n",
        )
        .unwrap();
        fs::write(source.path().join("z.rs"), "fn aardvark() {}\n").unwrap();
        let mut request = SearchRequest::new("aardvark", source.path());
        request.content = vec![ContentType::Docs, ContentType::Code];
        let hits = engine.search(request).unwrap().results;
        assert_eq!(hits[0].file_path, "z.rs");
    }

    #[test]
    fn related_search_prefers_equal_evidence_in_another_file_over_adjacent_chunks() {
        let (source, cache, _) = fixture();
        let mut config = SembleConfig::new(cache.path());
        config.desired_chunk_bytes = 38;
        fs::write(
            source.path().join("a.rs"),
            "fn one() { auth(); }\nfn two() { auth(); }\nfn three() { auth(); }\n",
        )
        .unwrap();
        fs::write(source.path().join("z.rs"), "fn four() { auth(); }\n").unwrap();
        let engine = SearchEngine::with_embedder(config, Arc::new(KeywordEmbedder));
        let hits = engine
            .find_related(FindRelatedRequest {
                repo: source.path().into(),
                file_path: "a.rs".into(),
                line: 1,
                top_k: 1,
                max_snippet_lines: Some(2),
                content: vec![],
            })
            .unwrap()
            .results;
        assert_ne!(hits[0].file_path, "a.rs");
    }

    #[test]
    fn path_and_parent_headings_retrieve_the_original_passage_after_reopening() {
        let (source, cache, _) = fixture();
        fs::write(
            source.path().join("a.md"),
            "# Other\n## Steps\nAdd the receipt for scheduled service.\n",
        )
        .unwrap();
        fs::write(
            source.path().join("zeppelin.md"),
            "# 归档\n## Steps\nAdd the receipt for scheduled service.\n",
        )
        .unwrap();
        let mut config = SembleConfig::new(cache.path());
        config.desired_chunk_bytes = 42;
        for _ in 0..2 {
            let engine = SearchEngine::with_embedder(config.clone(), Arc::new(KeywordEmbedder));
            for query in ["归档 receipt", "zeppelin receipt"] {
                let mut request = SearchRequest::new(query, source.path());
                request.content = vec![ContentType::Docs];
                request.top_k = 1;
                let hit = engine.search(request).unwrap().results.remove(0);
                assert_eq!(hit.file_path, "zeppelin.md", "{query}");
                assert!(
                    hit.content.as_deref().unwrap().contains("Add the receipt"),
                    "{query}: {hit:?}"
                );
                assert!(!hit.content.as_deref().unwrap().contains("path:"));
            }
        }
    }

    #[test]
    fn cached_snippets_respect_the_readers_file_size_limit() {
        let (source, cache, engine) = fixture();
        engine.refresh(source.path(), &[]).unwrap();
        let mut config = SembleConfig::new(cache.path());
        config.max_file_bytes = 64;
        let engine = SearchEngine::with_embedder(config, Arc::new(KeywordEmbedder));
        engine.prepare(source.path(), &[]).unwrap();
        fs::write(source.path().join("src/auth.rs"), "x".repeat(65)).unwrap();
        let result = engine.search(SearchRequest::new("authenticate_request", source.path()));
        assert!(matches!(result, Err(Error::InvalidRequest(message)) if message.contains("64")));
    }

    #[cfg(unix)]
    #[test]
    fn cached_snippets_reject_a_parent_redirected_outside_the_workspace() {
        let (source, cache, engine) = fixture();
        engine.refresh(source.path(), &[]).unwrap();
        drop(engine);
        let engine =
            SearchEngine::with_embedder(SembleConfig::new(cache.path()), Arc::new(KeywordEmbedder));
        engine.prepare(source.path(), &[]).unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("auth.rs"), "outside").unwrap();
        fs::remove_dir_all(source.path().join("src")).unwrap();
        std::os::unix::fs::symlink(outside.path(), source.path().join("src")).unwrap();
        let result = engine.search(SearchRequest::new("authenticate_request", source.path()));
        assert!(matches!(result, Err(Error::UnsafePath(_))));
    }

    #[test]
    fn a_prepared_symbol_lookup_needs_no_embedding_model() {
        struct IndexFixture;

        impl Embedder for IndexFixture {
            fn id(&self) -> &str {
                "minishlab/potion-code-16M-v2"
            }

            fn dimensions(&self) -> usize {
                256
            }

            fn encode(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
                Ok(vec![vec![0.0; self.dimensions()]; texts.len()])
            }
        }

        let (source, cache, _) = fixture();
        let config = SembleConfig::new(cache.path());
        SearchEngine::with_embedder(config.clone(), Arc::new(IndexFixture))
            .refresh(source.path(), &[])
            .unwrap();
        let engine = SearchEngine::with_default_model(config);
        engine.refresh(source.path(), &[]).unwrap();
        let results = engine
            .search(SearchRequest::new("authenticate_request", source.path()))
            .unwrap()
            .results;
        assert_eq!(results[0].file_path, "src/auth.rs");
        assert!(!cache.path().join("models").exists());
    }

    #[test]
    fn hybrid_search_returns_locations_and_bounded_snippets() {
        let (source, _cache, engine) = fixture();
        let response = engine
            .search(SearchRequest {
                query: "authenticate request".into(),
                repo: source.path().into(),
                top_k: 1,
                max_snippet_lines: Some(1),
                content: vec![ContentType::Code],
            })
            .unwrap();
        assert_eq!(response.results[0].file_path, "src/auth.rs");
        assert_eq!(
            response.results[0].content.as_deref(),
            Some("pub fn authenticate_request() {")
        );
    }

    #[test]
    fn bm25_recovers_lexical_matches_when_semantic_scores_are_tied() {
        let (source, _cache, engine) = fixture();
        fs::write(
            source.path().join("src/tracing.rs"),
            "pub fn write_record() {\n    let description = \"quasar chronicle telemetry durable\";\n}\n",
        )
        .unwrap();

        let response = engine
            .search(SearchRequest {
                query: "quasar chronicle telemetry durable".into(),
                repo: source.path().into(),
                top_k: 1,
                max_snippet_lines: Some(0),
                content: vec![ContentType::Code],
            })
            .unwrap();

        assert_eq!(response.results[0].file_path, "src/tracing.rs");
    }

    #[test]
    fn complete_multi_term_matches_rank_ahead_of_inferred_definitions() {
        let (source, cache, engine) = fixture();
        fs::write(
            source.path().join("src/definitions.rs"),
            "pub fn quasar_chronicle() {}\npub fn telemetry_durable() {}\n",
        )
        .unwrap();
        fs::write(
            source.path().join("src/literal.rs"),
            "pub fn diagnostic() {\n    let message = \"quasar chronicle telemetry durable\";\n}\n",
        )
        .unwrap();
        engine.prepare(source.path(), &[ContentType::Code]).unwrap();
        drop(engine);
        let engine =
            SearchEngine::with_embedder(SembleConfig::new(cache.path()), Arc::new(KeywordEmbedder));

        let response = engine
            .search(SearchRequest {
                query: "quasar chronicle telemetry durable".into(),
                repo: source.path().into(),
                top_k: 5,
                max_snippet_lines: Some(0),
                content: vec![ContentType::Code],
            })
            .unwrap();

        assert_eq!(response.results[0].file_path, "src/literal.rs");
        assert!(response
            .results
            .iter()
            .any(|result| result.file_path == "src/definitions.rs"));
    }

    #[test]
    fn qualified_methods_resolve_to_their_own_declarations_after_reopening() {
        let (source, cache, engine) = fixture();
        fs::write(
            source.path().join("src/workers.ts"),
            "export class AReporter {\n  run() { return 'report'; }\n}\n\nexport class ZWorker {\n  run() { return 'work'; }\n}\n",
        )
        .unwrap();
        fs::write(
            source.path().join("src/callers.ts"),
            "// ZWorker.run AReporter.run\nexport const description = 'ZWorker.run';\n",
        )
        .unwrap();
        engine.prepare(source.path(), &[]).unwrap();
        drop(engine);
        let reopened =
            SearchEngine::with_embedder(SembleConfig::new(cache.path()), Arc::new(KeywordEmbedder));

        for (query, line, snippet) in [
            ("ZWorker.run", 6, "  run() { return 'work'; }"),
            ("AReporter.run", 2, "  run() { return 'report'; }"),
        ] {
            let response = reopened
                .search(SearchRequest::new(query, source.path()))
                .unwrap();
            let locations: Vec<_> = response
                .results
                .iter()
                .map(|hit| {
                    (
                        hit.file_path.as_str(),
                        hit.start_line,
                        hit.end_line,
                        hit.content.as_deref(),
                    )
                })
                .collect();
            assert_eq!(locations, [("src/workers.ts", line, line, Some(snippet))]);
        }
    }

    #[test]
    fn qualified_declarations_keep_scope_and_do_not_hide_same_names_in_other_files() {
        let (source, _cache, engine) = fixture();
        fs::write(
            source.path().join("src/first.py"),
            "class Outer:\n    class Runner:\n        @staticmethod\n        def run():\n            return 1\n",
        )
        .unwrap();
        fs::write(
            source.path().join("src/second.py"),
            "class Outer:\n    class Runner:\n        def run(self):\n            return 2\n",
        )
        .unwrap();
        fs::write(
            source.path().join("src/decoy.py"),
            "class Runner:\n    def run(self):\n        return 3\n",
        )
        .unwrap();
        let response = engine
            .search(SearchRequest::new("Outer.Runner.run", source.path()))
            .unwrap();
        let locations: Vec<_> = response
            .results
            .iter()
            .map(|hit| (hit.file_path.as_str(), hit.start_line, hit.end_line))
            .collect();
        assert_eq!(locations, [("src/first.py", 4, 5), ("src/second.py", 3, 4)]);
    }

    #[test]
    fn prepare_reports_the_persisted_index_shape() {
        let (source, _cache, engine) = fixture();
        let stats = engine.prepare(source.path(), &[ContentType::Code]).unwrap();
        assert_eq!(stats.file_count, 2);
        assert_eq!(stats.chunk_count, 2);
        assert!(stats.source_bytes > 0);
        assert_eq!(stats.dimensions, 3);
    }

    #[test]
    fn disk_loaded_indexes_read_result_snippets_from_source() {
        let (source, cache, engine) = fixture();
        engine.prepare(source.path(), &[ContentType::Code]).unwrap();
        drop(engine);
        let reloaded =
            SearchEngine::with_embedder(SembleConfig::new(cache.path()), Arc::new(KeywordEmbedder));
        let response = reloaded
            .search(SearchRequest {
                query: "authenticate request".into(),
                repo: source.path().into(),
                top_k: 1,
                max_snippet_lines: Some(1),
                content: vec![ContentType::Code],
            })
            .unwrap();
        assert_eq!(
            response.results[0].content.as_deref(),
            Some("pub fn authenticate_request() {")
        );
    }

    #[test]
    fn disk_loaded_indexes_retain_bm25_search() {
        let (source, cache, engine) = fixture();
        fs::write(
            source.path().join("src/tracing.rs"),
            "pub fn write_record() {\n    let description = \"quasar chronicle telemetry durable\";\n}\n",
        )
        .unwrap();
        engine.prepare(source.path(), &[ContentType::Code]).unwrap();
        drop(engine);
        let reloaded =
            SearchEngine::with_embedder(SembleConfig::new(cache.path()), Arc::new(KeywordEmbedder));

        let response = reloaded
            .search(SearchRequest {
                query: "quasar chronicle telemetry durable".into(),
                repo: source.path().into(),
                top_k: 1,
                max_snippet_lines: Some(0),
                content: vec![ContentType::Code],
            })
            .unwrap();

        assert_eq!(response.results[0].file_path, "src/tracing.rs");
    }

    #[test]
    fn explicit_refresh_makes_modified_files_searchable_during_the_cache_window() {
        let (source, _cache, engine) = fixture();
        engine.prepare(source.path(), &[ContentType::Code]).unwrap();
        fs::write(
            source.path().join("src/auth.rs"),
            "pub fn parse_request() {\n    parse_payload();\n    validate_fields();\n}\n",
        )
        .unwrap();

        let stale = engine
            .search(SearchRequest {
                query: "parse_request".into(),
                repo: source.path().into(),
                top_k: 1,
                max_snippet_lines: Some(3),
                content: vec![ContentType::Code],
            })
            .unwrap();
        assert!(!stale.results[0]
            .content
            .as_deref()
            .unwrap_or_default()
            .contains("parse_request"));

        engine.refresh(source.path(), &[ContentType::Code]).unwrap();
        let response = engine
            .search(SearchRequest {
                query: "parse_request".into(),
                repo: source.path().into(),
                top_k: 1,
                max_snippet_lines: Some(0),
                content: vec![ContentType::Code],
            })
            .unwrap();

        assert_eq!(response.results[0].file_path, "src/auth.rs");
        assert!(response.results[0].score >= 1.0);
    }

    #[test]
    fn explicit_refresh_makes_new_files_available_to_related_search() {
        let (source, _cache, engine) = fixture();
        engine.prepare(source.path(), &[ContentType::Code]).unwrap();
        fs::write(
            source.path().join("src/parser.rs"),
            "pub fn parse_document() {\n    parse_payload();\n}\n",
        )
        .unwrap();
        engine.refresh(source.path(), &[ContentType::Code]).unwrap();

        let response = engine
            .find_related(FindRelatedRequest {
                repo: source.path().into(),
                file_path: "src/parser.rs".into(),
                line: 1,
                top_k: 1,
                max_snippet_lines: Some(0),
                content: vec![ContentType::Code],
            })
            .unwrap();

        assert_eq!(response.results.len(), 1);
        assert_ne!(response.results[0].file_path, "src/parser.rs");
    }

    #[test]
    fn prepare_removes_deleted_files_from_the_index() {
        let (source, _cache, engine) = fixture();
        engine.prepare(source.path(), &[ContentType::Code]).unwrap();
        fs::remove_file(source.path().join("src/auth.rs")).unwrap();

        let stats = engine.prepare(source.path(), &[ContentType::Code]).unwrap();

        assert_eq!(stats.file_count, 1);
        assert_eq!(stats.chunk_count, 1);
    }

    #[test]
    fn related_search_excludes_the_source_chunk() {
        let (source, _cache, engine) = fixture();
        let response = engine
            .find_related(FindRelatedRequest {
                repo: source.path().into(),
                file_path: "src/auth.rs".into(),
                line: 1,
                top_k: 1,
                max_snippet_lines: Some(2),
                content: vec![ContentType::Code],
            })
            .unwrap();
        assert_eq!(response.results.len(), 1);
        assert_ne!(response.results[0].file_path, "src/auth.rs");
    }

    #[test]
    fn a_documented_behavior_returns_its_implementation_among_the_first_two_snippets() {
        let source = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let prose =
            "/** A dormant lease is renewed before its holder can spend the reserved balance. */";
        fs::write(
            source.path().join("ledger.ts"),
            format!(
                "{prose}\nexport function apply(entry: Entry) {{ return entry.transfer(); }}\n"
            ),
        )
        .unwrap();
        fs::write(source.path().join("notes.ts"), format!("{prose}\n")).unwrap();
        let mut config = SembleConfig::new(cache.path());
        config.desired_chunk_bytes = 60;
        for engine in [
            SearchEngine::with_embedder(config.clone(), Arc::new(KeywordEmbedder)),
            SearchEngine::with_embedder(config, Arc::new(KeywordEmbedder)),
        ] {
            let mut request = SearchRequest::new(
                "where is a dormant lease renewed before spending a reserved balance",
                source.path(),
            );
            request.top_k = 2;
            let hits = engine.search(request).unwrap().results;
            assert!(
                hits.iter().any(|r| r.file_path == "ledger.ts"
                    && r.content.as_deref().unwrap().contains("function apply")),
                "only found {:?}",
                hits.iter()
                    .map(|r| (&r.file_path, r.start_line, r.end_line))
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn natural_language_can_find_a_declaration_from_a_split_function_body() {
        let source = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        fs::write(
            source.path().join("pipeline.rs"),
            concat!(
                "fn execute_pipeline() {\n",
                "    let state = read_input();\n",
                "    let token = read_token();\n",
                "    let result = enforce_authentication_policy(token);\n",
                "    complete(state, result);\n",
                "}\n",
                "fn unrelated() { publish_metric(); }\n",
            ),
        )
        .unwrap();
        let mut config = SembleConfig::new(cache.path());
        config.desired_chunk_bytes = 65;
        for engine in [
            SearchEngine::with_embedder(config.clone(), Arc::new(KeywordEmbedder)),
            SearchEngine::with_embedder(config, Arc::new(KeywordEmbedder)),
        ] {
            let mut request = SearchRequest::new(
                "where does the authentication policy take effect",
                source.path(),
            );
            request.top_k = 1;
            let results = engine.search(request).unwrap().results;
            assert_eq!(results[0].start_line, 1);
            assert!(results[0]
                .content
                .as_deref()
                .unwrap()
                .contains("fn execute_pipeline"));
        }
    }

    #[test]
    fn exact_lookup_finds_typed_definitions_before_unrelated_mentions() {
        let (source, _cache, engine) = fixture();
        let cases = [
            ("src/reader.h", "extract_frame", "template<typename T>\nT& extract_frame(T& frame) { return frame; }\n"),
            ("src/Decoder.java", "decodeFrame", "class Decoder {\n  public byte[] decodeFrame(byte[] buffer) { return buffer; }\n}\n"),
            ("src/decoder.go", "ReadFrame", "package file\nfunc (d *Decoder) ReadFrame(buffer []byte) []byte { return buffer }\n"),
        ];
        for (path, symbol, contents) in cases {
            fs::write(source.path().join(path), contents).unwrap();
            fs::write(
                source.path().join(format!("src/{symbol}_references.rs")),
                format!("fn references() {{\n    {symbol}();\n}}\n"),
            )
            .unwrap();
        }
        for (path, symbol, _) in cases {
            let mut request = SearchRequest::new(symbol, source.path());
            request.top_k = 1;
            let hits = engine.search(request).unwrap().results;
            assert_eq!(
                hits[0].file_path, path,
                "{symbol} must match its definition, not a mention"
            );
            assert!(
                hits[0].score >= 1.0,
                "{symbol} must be in the definition index"
            );
            assert!(hits[0].start_line <= 2 && hits[0].end_line >= 2);
        }
    }

    fn paths(engine: &SearchEngine, root: &Path, query: &str, top_k: usize) -> Vec<String> {
        let mut request = SearchRequest::new(query, root);
        request.top_k = top_k;
        engine
            .search(request)
            .unwrap()
            .results
            .into_iter()
            .map(|hit| hit.file_path)
            .collect()
    }

    #[test]
    fn enum_members_resolve_to_the_enum_that_declares_them() {
        let (source, _cache, engine) = fixture();
        let cases = [
            (
                "src/attempt.rs",
                "pub enum Attempt {\n    SharedPrefix,\n    Isolated,\n}\n",
                ["SharedPrefix", "Attempt::SharedPrefix"],
            ),
            (
                "src/flags.ts",
                "export enum Flags {\n  SKIP_MARKER = '__skip',\n  RAW_MARKER,\n}\n",
                ["RAW_MARKER", "Flags.SKIP_MARKER"],
            ),
            (
                "src/Token.java",
                "enum Token {\n  END_OF_INPUT,\n  BEGIN_INPUT;\n}\n",
                ["END_OF_INPUT", "Token.BEGIN_INPUT"],
            ),
            (
                "src/level.h",
                "enum class Level {\n  kVerboseTrace,\n  kQuietTrace = 4,\n};\n",
                ["kVerboseTrace", "Level::kQuietTrace"],
            ),
        ];
        for (path, contents, queries) in &cases {
            fs::write(source.path().join(path), contents).unwrap();
            for (index, query) in queries.iter().enumerate() {
                fs::write(
                    source.path().join(format!(
                        "src/use{index}_{}.rs",
                        path.replace(['/', '.'], "_")
                    )),
                    format!("fn consume() {{\n    handle({query});\n    again({query});\n}}\n"),
                )
                .unwrap();
            }
        }
        for (path, _, queries) in cases {
            for query in queries {
                assert_eq!(paths(&engine, source.path(), query, 1), [path], "{query}");
            }
        }
        // A type of the same name is what the name refers to first.
        fs::write(
            source.path().join("src/isolated.rs"),
            "pub struct Isolated {\n    id: u32,\n}\n",
        )
        .unwrap();
        engine.prepare(source.path(), &[]).unwrap();
        assert_eq!(
            paths(&engine, source.path(), "Isolated", 2),
            ["src/isolated.rs", "src/attempt.rs"]
        );
    }

    #[test]
    fn a_verbatim_identifier_outranks_places_that_share_only_its_words() {
        let (source, _cache, engine) = fixture();
        for index in 0..6 {
            fs::write(
                source.path().join(format!("src/noise{index}.rs")),
                "fn noise() {\n    shared(); shared(); prefix(); prefix(); shared(); prefix();\n}\n",
            )
            .unwrap();
        }
        fs::write(
            source.path().join("src/state.rs"),
            "fn advance(state: &mut State) {\n    let total = state.first + state.second + state.third;\n    state.sharedPrefix = total;\n}\n",
        )
        .unwrap();
        assert_eq!(
            paths(&engine, source.path(), "sharedPrefix", 5),
            ["src/state.rs"]
        );
    }

    #[test]
    fn a_name_that_explains_one_word_of_a_question_does_not_displace_the_evidence() {
        let (source, _cache, engine) = fixture();
        fs::write(
            source.path().join("src/dispatch.rs"),
            "fn assign_affinity(body: &mut Body) {\n    // Parse the prompt cache lifetime of one conversation.\n    body.insert(prompt_cache_lifetime);\n}\n",
        )
        .unwrap();
        for (index, name) in ["Cache", "Conversation", "Provider", "Request", "Lifetime"]
            .iter()
            .enumerate()
        {
            fs::write(
                source.path().join(format!("src/type{index}.rs")),
                format!("pub struct {name} {{\n    id: u32,\n}}\n"),
            )
            .unwrap();
        }
        // As in a real repository, most chunks are not candidates of either ranking.
        for index in 0..40 {
            fs::write(
                source.path().join(format!("src/parser{index}.rs")),
                format!("fn parse_{index}() {{\n    parse(request, provider, cache, conversation, lifetime);\n}}\n"),
            )
            .unwrap();
        }
        let question = "where does the provider request parse the prompt cache lifetime that belongs to one conversation";
        assert_eq!(
            paths(&engine, source.path(), question, 1),
            ["src/dispatch.rs"]
        );
    }

    #[test]
    fn a_name_that_explains_much_of_a_short_question_still_comes_first() {
        let (source, _cache, engine) = fixture();
        fs::write(
            source.path().join("src/renderer.rs"),
            "pub fn create_renderer(options: Options) {\n    run(options);\n}\n",
        )
        .unwrap();
        for index in 0..4 {
            fs::write(
                source.path().join(format!("src/host{index}.rs")),
                "fn setup() {\n    // custom host operations, custom host operations\n    renderer(custom, host, operations);\n}\n",
            )
            .unwrap();
        }
        assert_eq!(
            paths(
                &engine,
                source.path(),
                "create a custom renderer from host operations",
                1
            ),
            ["src/renderer.rs"]
        );
    }

    #[test]
    fn an_exact_name_search_shows_the_definition_line() {
        let source = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        fs::write(
            source.path().join("lib.py"),
            concat!(
                "def small(): return 1\n",
                "def large(\n",
                "    first,\n",
                "    second,\n",
                "):\n",
                "    alpha = first\n",
                "    beta = second\n",
                "    gamma = alpha + beta\n",
                "    delta = gamma * 2\n",
                "    epsilon = delta - 1\n",
                "    zeta = epsilon + 2\n",
                "    eta = zeta * 3\n",
                "    theta = eta - 4\n",
                "    iota = theta + 5\n",
                "    return iota\n",
            ),
        )
        .unwrap();
        let mut config = SembleConfig::new(cache.path());
        config.desired_chunk_bytes = 120;
        let prepared = SearchEngine::with_embedder(config.clone(), Arc::new(KeywordEmbedder));
        prepared.prepare(source.path(), &[]).unwrap();
        drop(prepared);
        for engine in [
            SearchEngine::with_embedder(config.clone(), Arc::new(KeywordEmbedder)),
            SearchEngine::with_embedder(config, Arc::new(KeywordEmbedder)),
        ] {
            let mut request = SearchRequest::new("large", source.path());
            request.top_k = 1;
            let results = engine.search(request).unwrap().results;
            assert_eq!(results[0].start_line, 2);
            assert!(
                results[0]
                    .content
                    .as_deref()
                    .unwrap_or_default()
                    .starts_with("def large("),
                "the snippet must open on the definition, got:\n{}",
                results[0].content.as_deref().unwrap_or_default()
            );
        }
    }

    #[test]
    fn an_exact_name_search_shows_a_later_definition_in_a_shared_chunk() {
        let source = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        fs::write(
            source.path().join("lib.py"),
            concat!(
                "def alpha():\n",
                "    return 1\n",
                "\n",
                "def beta():\n",
                "    return 2\n",
                "\n",
                "def gamma():\n",
                "    return 3\n",
                "\n",
                "def delta():\n",
                "    return 4\n",
            ),
        )
        .unwrap();
        for engine in [
            SearchEngine::with_embedder(SembleConfig::new(cache.path()), Arc::new(KeywordEmbedder)),
            SearchEngine::with_embedder(SembleConfig::new(cache.path()), Arc::new(KeywordEmbedder)),
        ] {
            let mut request = SearchRequest::new("delta", source.path());
            request.top_k = 1;
            let results = engine.search(request).unwrap().results;
            assert_eq!(results[0].start_line, 10);
            assert_eq!(
                results[0]
                    .content
                    .as_deref()
                    .unwrap_or_default()
                    .lines()
                    .next(),
                Some("def delta():"),
                "the snippet must open on the fourth definition, got:\n{}",
                results[0].content.as_deref().unwrap_or_default()
            );
        }
    }

    #[test]
    fn top_k_preserves_full_ranking_order_at_ties_and_zero_boundaries() {
        let scores = [0.0, 2.0, 1.0, 2.0, -4.0, 2.0, 1.0];
        let positive = [1, 3, 5, 2, 6];
        let all = [1, 3, 5, 2, 6, 0, 4];
        for limit in 0..=scores.len() + 1 {
            assert_eq!(
                rank_scores(&scores, limit, false),
                all[..limit.min(all.len())]
            );
            assert_eq!(
                rank_scores(&scores, limit, true),
                positive[..limit.min(positive.len())]
            );
        }
    }

    #[test]
    fn invalid_queries_fail_before_indexing() {
        let (_source, _cache, engine) = fixture();
        let request = SearchRequest::new("", "/missing");
        assert!(matches!(
            engine.search(request),
            Err(Error::InvalidRequest(_))
        ));
    }

    #[test]
    fn distinguishes_literal_fragments_from_behavior_queries() {
        assert!(is_literal_query("Semble Code Search"));
        assert!(is_literal_query(
            "MCP tool not found server not found permission denied"
        ));
        assert!(!is_literal_query(
            "dispatch built-in MCP tool calls to the registered server implementation"
        ));
        assert!(!is_literal_query("create a concurrent React DOM root"));
    }

    #[test]
    fn path_and_section_queries_do_not_match_unrelated_chunks_through_lexical_labels() {
        let source = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        fs::create_dir_all(source.path().join("src")).unwrap();
        fs::create_dir_all(source.path().join("docs")).unwrap();
        fs::write(source.path().join("src/plain.rs"), "pub fn alpha() {}\n").unwrap();
        fs::write(
            source.path().join("src/path.rs"),
            "pub fn route_path() {}\n",
        )
        .unwrap();
        fs::write(
            source.path().join("docs/a.md"),
            "# Section\ngeneral notes\n",
        )
        .unwrap();
        fs::write(source.path().join("docs/b.md"), "# Other\ngeneral notes\n").unwrap();
        let engine =
            SearchEngine::with_embedder(SembleConfig::new(cache.path()), Arc::new(KeywordEmbedder));
        let path_hits = paths(&engine, source.path(), "Path", 5);
        assert!(
            path_hits.iter().any(|path| path == "src/path.rs"),
            "{path_hits:?}"
        );
        assert!(
            !path_hits.iter().any(|path| path == "src/plain.rs"),
            "pseudo token 'path:' must not match unrelated chunks: {path_hits:?}"
        );
        let section_hits = paths(&engine, source.path(), "Section", 5);
        assert_eq!(
            section_hits,
            ["docs/a.md"],
            "pseudo token 'section:' leaked"
        );
    }
}
