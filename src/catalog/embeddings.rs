use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Default dense vector dimensionality for local semantic hashing.
pub const DEFAULT_EMBEDDING_DIM: usize = 256;

/// Default half-life (7 days in seconds) for [`FrecencyTracker`] exponential decay.
pub const DEFAULT_FRECENCY_HALF_LIFE_SECS: f64 = 7.0 * 24.0 * 60.0 * 60.0;

const DEFAULT_RRF_K: f64 = 60.0;

/// Computes the cosine similarity between two dense vectors in `[-1.0, 1.0]`.
///
/// Returns `0.0` if either vector is empty, has mismatched length, or has zero norm.
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f64 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }

    let mut dot = 0.0_f64;
    let mut norm_a = 0.0_f64;
    let mut norm_b = 0.0_f64;

    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = f64::from(x);
        let yf = f64::from(y);
        dot += xf * yf;
        norm_a += xf * xf;
        norm_b += yf * yf;
    }

    let denom = norm_a.sqrt() * norm_b.sqrt();
    if denom <= f64::EPSILON {
        0.0
    } else {
        (dot / denom).clamp(-1.0, 1.0)
    }
}

/// Generates a normalized fixed-dimension dense vector using token + character n-gram
/// signed feature hashing (sublinear TF weighting).
pub fn embed_text(text: &str, dim: usize) -> Vec<f32> {
    if dim == 0 {
        return Vec::new();
    }
    let mut vec = compute_tf_vector(text, dim);
    l2_normalize(&mut vec);
    vec
}

#[derive(Debug, Clone)]
struct IndexedDocument {
    id: String,
    tf_vec: Vec<f32>,
    touched_buckets: Vec<usize>,
}

/// Local semantic vector index using character n-gram + token TF-IDF dense hashing
/// with cosine similarity search.
#[derive(Debug, Clone)]
pub struct SemanticIndex {
    dim: usize,
    docs: Vec<IndexedDocument>,
    id_to_idx: HashMap<String, usize>,
    bucket_df: Vec<usize>,
}

impl Default for SemanticIndex {
    fn default() -> Self {
        Self::new(DEFAULT_EMBEDDING_DIM)
    }
}

impl SemanticIndex {
    /// Creates an empty [`SemanticIndex`] with `dim`-dimensional embeddings.
    ///
    /// A `dim` of `0` falls back to [`DEFAULT_EMBEDDING_DIM`].
    pub fn new(dim: usize) -> Self {
        let effective_dim = if dim == 0 { DEFAULT_EMBEDDING_DIM } else { dim };
        Self {
            dim: effective_dim,
            docs: Vec::new(),
            id_to_idx: HashMap::new(),
            bucket_df: vec![0; effective_dim],
        }
    }

    /// Returns the embedding vector dimensionality.
    pub fn dim(&self) -> usize {
        self.dim
    }

    /// Returns the number of indexed documents.
    pub fn len(&self) -> usize {
        self.docs.len()
    }

    /// Returns `true` if no documents are indexed.
    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    /// Inserts or replaces a document in the index.
    pub fn upsert_document(&mut self, id: impl Into<String>, text: &str) {
        let id = id.into();
        if let Some(&existing_idx) = self.id_to_idx.get(&id) {
            for &bucket in &self.docs[existing_idx].touched_buckets {
                self.bucket_df[bucket] = self.bucket_df[bucket].saturating_sub(1);
            }
            let (tf_vec, touched_buckets) = compute_tf_vector_with_buckets(text, self.dim);
            for &bucket in &touched_buckets {
                self.bucket_df[bucket] += 1;
            }
            self.docs[existing_idx].tf_vec = tf_vec;
            self.docs[existing_idx].touched_buckets = touched_buckets;
            return;
        }

        let (tf_vec, touched_buckets) = compute_tf_vector_with_buckets(text, self.dim);
        for &bucket in &touched_buckets {
            self.bucket_df[bucket] += 1;
        }
        let idx = self.docs.len();
        self.docs.push(IndexedDocument {
            id: id.clone(),
            tf_vec,
            touched_buckets,
        });
        self.id_to_idx.insert(id, idx);
    }

    /// Removes a document by `id`, returning `true` if it existed.
    pub fn remove_document(&mut self, id: &str) -> bool {
        let Some(idx) = self.id_to_idx.remove(id) else {
            return false;
        };
        for &bucket in &self.docs[idx].touched_buckets {
            self.bucket_df[bucket] = self.bucket_df[bucket].saturating_sub(1);
        }
        self.docs.swap_remove(idx);
        if idx < self.docs.len() {
            let moved_id = self.docs[idx].id.clone();
            self.id_to_idx.insert(moved_id, idx);
        }
        true
    }

    /// Returns the normalized TF-IDF embedding vector for `text` using this index's
    /// current document frequencies.
    pub fn embed_with_idf(&self, text: &str) -> Vec<f32> {
        let mut vec = compute_tf_vector(text, self.dim);
        let idf = self.idf_weights();
        for (val, w) in vec.iter_mut().zip(idf.iter()) {
            *val *= *w;
        }
        l2_normalize(&mut vec);
        vec
    }

    /// Searches indexed documents by cosine similarity against `query`, returning up to
    /// `limit` `(id, score)` pairs sorted by descending similarity.
    pub fn search(&self, query: &str, limit: usize) -> Vec<(String, f64)> {
        if limit == 0 || self.docs.is_empty() || query.trim().is_empty() {
            return Vec::new();
        }

        let idf = self.idf_weights();
        let mut query_vec = compute_tf_vector(query, self.dim);
        for (val, &w) in query_vec.iter_mut().zip(idf.iter()) {
            *val *= w;
        }
        l2_normalize(&mut query_vec);

        let query_norm_sq: f64 = query_vec.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
        if query_norm_sq <= f64::EPSILON {
            return Vec::new();
        }

        let mut scored = Vec::with_capacity(self.docs.len());
        for doc in &self.docs {
            let mut dot = 0.0_f64;
            let mut doc_norm_sq = 0.0_f64;
            for i in 0..self.dim {
                let d_weighted = f64::from(doc.tf_vec[i]) * f64::from(idf[i]);
                if d_weighted != 0.0 {
                    doc_norm_sq += d_weighted * d_weighted;
                    dot += f64::from(query_vec[i]) * d_weighted;
                }
            }
            if doc_norm_sq <= f64::EPSILON {
                continue;
            }
            let sim = dot / doc_norm_sq.sqrt();
            if sim > 0.0 {
                scored.push((doc.id.clone(), sim));
            }
        }

        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        scored.truncate(limit);
        scored
    }

    fn idf_weights(&self) -> Vec<f32> {
        let n = self.docs.len() as f32;
        self.bucket_df
            .iter()
            .map(|&df| ((n + 1.0) / (df as f32 + 1.0)).ln() + 1.0)
            .collect()
    }
}

/// Fuses multiple ranked `(id, score)` lists using Reciprocal Rank Fusion (RRF):
/// `score(id) = sum(1.0 / (k + rank_1based))`.
///
/// Duplicate `id`s within a single ranking list keep only their first (highest) rank.
/// Results are sorted descending by fused RRF score, breaking ties by `id` ascending.
pub fn rrf_fuse(rankings: &[Vec<(String, f64)>], k: f64) -> Vec<(String, f64)> {
    let effective_k = if k.is_finite() && k >= 0.0 {
        k
    } else {
        DEFAULT_RRF_K
    };

    let mut fused: HashMap<String, f64> = HashMap::new();
    for list in rankings {
        let mut seen_in_list: HashSet<&str> = HashSet::with_capacity(list.len());
        for (idx, (id, _raw_score)) in list.iter().enumerate() {
            if !seen_in_list.insert(id.as_str()) {
                continue;
            }
            let rank = (idx + 1) as f64;
            let contrib = 1.0 / (effective_k + rank);
            *fused.entry(id.clone()).or_insert(0.0) += contrib;
        }
    }

    let mut out: Vec<(String, f64)> = fused.into_iter().collect();
    out.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    out
}

/// Curated developer synonym clusters used by [`expand_synonyms`].
const SYNONYM_GROUPS: &[&[&str]] = &[
    &["db", "database", "sql", "postgres", "sqlite"],
    &["k8s", "kubernetes", "kubectl", "helm"],
    &["ts", "typescript"],
    &["js", "javascript"],
    &["py", "python"],
    &["rs", "rust", "cargo"],
    &["docker", "container", "containers", "oci"],
    &["auth", "oauth", "jwt", "authentication", "sso"],
    &["test", "tests", "testing", "qa", "spec"],
    &["doc", "docs", "documentation", "readme"],
    &["perf", "performance", "benchmark", "profiling"],
    &["sec", "security", "audit", "vulnerability"],
    &["api", "rest", "graphql", "endpoint"],
    &["git", "github", "pr", "commit"],
    &["ci", "cd", "cicd", "pipeline", "workflow"],
    &["cfg", "config", "configuration", "settings"],
    &["env", "environment", "dotenv"],
    &["fs", "file", "filesystem", "files"],
    &["log", "logs", "logging", "observability", "tracing"],
    &["ui", "frontend", "css", "html"],
    &["cli", "terminal", "shell", "bash"],
    &["msg", "message", "queue", "pubsub"],
    &["llm", "ai", "agent", "prompt"],
];

/// Expands a query string with curated developer synonyms (e.g., `db` <-> `database` <-> `sql`,
/// `k8s` <-> `kubernetes`, `ts` <-> `typescript`, `py` <-> `python`, `docker` <-> `container`,
/// `auth` <-> `oauth` <-> `jwt`, `test` <-> `qa` <-> `spec`).
///
/// Original query terms appear first, followed by deduplicated synonym expansions.
pub fn expand_synonyms(query: &str) -> Vec<String> {
    let tokens = tokenize_words(query);
    if tokens.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for token in &tokens {
        if seen.insert(token.clone()) {
            out.push(token.clone());
        }
    }

    for token in &tokens {
        for group in SYNONYM_GROUPS {
            if group.contains(&token.as_str()) {
                for &synonym in *group {
                    let s = synonym.to_string();
                    if seen.insert(s.clone()) {
                        out.push(s);
                    }
                }
            }
        }
    }

    out
}

/// Usage metadata tracked per item in [`FrecencyTracker`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrecencyRecord {
    pub count: u64,
    pub last_used_secs: u64,
}

/// Tracks usage frequency and recency with exponential time decay.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrecencyTracker {
    records: HashMap<String, FrecencyRecord>,
    half_life_secs: f64,
}

impl Default for FrecencyTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl FrecencyTracker {
    /// Creates a new tracker with the default 7-day half-life.
    pub fn new() -> Self {
        Self::with_half_life_secs(DEFAULT_FRECENCY_HALF_LIFE_SECS)
    }

    /// Creates a new tracker with a custom exponential decay `half_life_secs`.
    ///
    /// Non-positive or non-finite values fall back to [`DEFAULT_FRECENCY_HALF_LIFE_SECS`].
    pub fn with_half_life_secs(half_life_secs: f64) -> Self {
        let effective = if half_life_secs.is_finite() && half_life_secs > 0.0 {
            half_life_secs
        } else {
            DEFAULT_FRECENCY_HALF_LIFE_SECS
        };
        Self {
            records: HashMap::new(),
            half_life_secs: effective,
        }
    }

    /// Records a usage event for `id` at unix timestamp `now_secs`.
    pub fn record_usage(&mut self, id: &str, now_secs: u64) {
        self.records
            .entry(id.to_string())
            .and_modify(|rec| {
                rec.count = rec.count.saturating_add(1);
                rec.last_used_secs = rec.last_used_secs.max(now_secs);
            })
            .or_insert(FrecencyRecord {
                count: 1,
                last_used_secs: now_secs,
            });
    }

    /// Records a usage event for `id` at the current system time.
    pub fn record_now(&mut self, id: &str) {
        self.record_usage(id, current_unix_secs());
    }

    /// Computes the exponential-decay frecency score for `id` at `now_secs`:
    /// `count * 0.5 ^ (age_secs / half_life_secs)`.
    pub fn score(&self, id: &str, now_secs: u64) -> f64 {
        let Some(rec) = self.records.get(id) else {
            return 0.0;
        };
        let age_secs = now_secs.saturating_sub(rec.last_used_secs) as f64;
        let decay = 0.5_f64.powf(age_secs / self.half_life_secs);
        (rec.count as f64) * decay
    }

    /// Returns the raw [`FrecencyRecord`] for `id`, if recorded.
    pub fn get(&self, id: &str) -> Option<&FrecencyRecord> {
        self.records.get(id)
    }

    /// Returns up to `limit` tracked IDs ordered by descending frecency score at `now_secs`.
    pub fn top_k(&self, now_secs: u64, limit: usize) -> Vec<(String, f64)> {
        if limit == 0 {
            return Vec::new();
        }
        let mut out: Vec<(String, f64)> = self
            .records
            .keys()
            .map(|id| (id.clone(), self.score(id, now_secs)))
            .collect();
        out.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        out.truncate(limit);
        out
    }

    /// Returns the number of tracked items.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Returns `true` if no items have been recorded.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

#[derive(Debug, Clone)]
struct LruEntry {
    content: String,
    generation: u64,
}

/// Bounded in-memory LRU cache for loaded skill Markdown content.
#[derive(Debug, Clone)]
pub struct LruSkillCache {
    capacity: usize,
    entries: HashMap<String, LruEntry>,
    order: VecDeque<(String, u64)>,
    next_gen: u64,
}

impl LruSkillCache {
    /// Creates an LRU cache holding up to `capacity` skill documents.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::with_capacity(capacity),
            order: VecDeque::with_capacity(capacity),
            next_gen: 0,
        }
    }

    /// Returns the configured maximum capacity.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the number of cached documents.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if the cache contains no documents.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns `true` if `key` is cached without updating LRU recency.
    pub fn contains(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    /// Returns cached Markdown without updating LRU recency.
    pub fn peek(&self, key: &str) -> Option<&str> {
        self.entries.get(key).map(|entry| entry.content.as_str())
    }

    /// Looks up `key` and marks it as most-recently used.
    pub fn get(&mut self, key: &str) -> Option<&str> {
        if !self.entries.contains_key(key) {
            return None;
        }
        self.next_gen = self.next_gen.wrapping_add(1);
        let gen_id = self.next_gen;
        if let Some(entry) = self.entries.get_mut(key) {
            entry.generation = gen_id;
        }
        self.order.push_back((key.to_string(), gen_id));
        self.maybe_compact_order();
        self.entries.get(key).map(|entry| entry.content.as_str())
    }

    /// Inserts or updates `key` with `content`, evicting the least-recently used entry
    /// if the cache is at capacity.
    pub fn put(&mut self, key: impl Into<String>, content: impl Into<String>) {
        if self.capacity == 0 {
            return;
        }

        let key = key.into();
        let content = content.into();
        self.next_gen = self.next_gen.wrapping_add(1);
        let gen_id = self.next_gen;

        if let Some(existing) = self.entries.get_mut(&key) {
            existing.content = content;
            existing.generation = gen_id;
            self.order.push_back((key, gen_id));
            self.maybe_compact_order();
            return;
        }

        while self.entries.len() >= self.capacity {
            let Some((candidate_key, candidate_gen)) = self.order.pop_front() else {
                break;
            };
            let is_live = self
                .entries
                .get(&candidate_key)
                .is_some_and(|e| e.generation == candidate_gen);
            if is_live {
                self.entries.remove(&candidate_key);
            }
        }

        self.entries.insert(
            key.clone(),
            LruEntry {
                content,
                generation: gen_id,
            },
        );
        self.order.push_back((key, gen_id));
        self.maybe_compact_order();
    }

    /// Removes `key` from the cache, returning its stored Markdown if present.
    pub fn remove(&mut self, key: &str) -> Option<String> {
        self.entries.remove(key).map(|entry| entry.content)
    }

    /// Evicts all cached entries.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    fn maybe_compact_order(&mut self) {
        let threshold = self.capacity.saturating_mul(4).max(16);
        if self.order.len() <= threshold {
            return;
        }
        let entries = &self.entries;
        self.order
            .retain(|(k, g)| entries.get(k).is_some_and(|entry| entry.generation == *g));
    }
}

struct TagRule {
    tag: &'static str,
    keywords: &'static [&'static str],
}

const AUTO_TAG_RULES: &[TagRule] = &[
    TagRule {
        tag: "rust",
        keywords: &["rust", "cargo", "clippy", "rustc", "crate", "tokio"],
    },
    TagRule {
        tag: "python",
        keywords: &["python", "pytest", "pip", "uv", "poetry", "pyproject"],
    },
    TagRule {
        tag: "typescript",
        keywords: &["typescript", "tsconfig", "tsx"],
    },
    TagRule {
        tag: "javascript",
        keywords: &["javascript", "nodejs", "npm", "pnpm", "bun"],
    },
    TagRule {
        tag: "docker",
        keywords: &["docker", "dockerfile", "container", "compose"],
    },
    TagRule {
        tag: "kubernetes",
        keywords: &["kubernetes", "k8s", "kubectl", "helm", "pod"],
    },
    TagRule {
        tag: "database",
        keywords: &[
            "database",
            "sql",
            "postgres",
            "postgresql",
            "sqlite",
            "mysql",
            "redis",
        ],
    },
    TagRule {
        tag: "git",
        keywords: &["git", "github", "gitlab", "commit", "branch", "rebase"],
    },
    TagRule {
        tag: "security",
        keywords: &[
            "security",
            "oauth",
            "jwt",
            "auth",
            "authentication",
            "vulnerability",
            "cve",
            "secret",
        ],
    },
    TagRule {
        tag: "testing",
        keywords: &["test", "tests", "testing", "qa", "spec", "benchmark"],
    },
    TagRule {
        tag: "api",
        keywords: &["api", "rest", "graphql", "grpc", "openapi", "endpoint"],
    },
    TagRule {
        tag: "ci-cd",
        keywords: &["ci", "cd", "cicd", "workflow", "pipeline", "actions"],
    },
    TagRule {
        tag: "frontend",
        keywords: &["react", "nextjs", "frontend", "css", "html", "tailwind"],
    },
    TagRule {
        tag: "cloud",
        keywords: &["aws", "gcp", "azure", "terraform", "cloud"],
    },
    TagRule {
        tag: "mcp",
        keywords: &["mcp", "jsonrpc", "conduit"],
    },
];

/// Heuristically extracts relevant tags from a skill's `title` and `body` when
/// frontmatter omits explicit tags.
///
/// Title matches receive higher weight than body matches; returns up to 8 tags ordered by
/// descending relevance score (ties broken alphabetically).
pub fn auto_tag_content(title: &str, body: &str) -> Vec<String> {
    const MAX_AUTO_TAGS: usize = 8;

    let title_tokens: HashSet<String> = tokenize_words(title).into_iter().collect();
    let body_tokens = tokenize_words(body);
    let mut body_counts: HashMap<String, usize> = HashMap::new();
    for tok in body_tokens {
        *body_counts.entry(tok).or_insert(0) += 1;
    }

    let mut scored: Vec<(&'static str, usize)> = Vec::new();
    for rule in AUTO_TAG_RULES {
        let mut score = 0usize;
        for &kw in rule.keywords {
            if title_tokens.contains(kw) {
                score += 3;
            }
            if let Some(&cnt) = body_counts.get(kw) {
                score += cnt.min(3);
            }
        }
        if score > 0 {
            scored.push((rule.tag, score));
        }
    }

    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    scored.truncate(MAX_AUTO_TAGS);
    scored.into_iter().map(|(tag, _)| tag.to_string()).collect()
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn compute_tf_vector(text: &str, dim: usize) -> Vec<f32> {
    compute_tf_vector_with_buckets(text, dim).0
}

fn compute_tf_vector_with_buckets(text: &str, dim: usize) -> (Vec<f32>, Vec<usize>) {
    let mut feature_counts: HashMap<u64, usize> = HashMap::new();
    for token in tokenize_words(text) {
        let tok_hash = fnv1a_64(b"tok:", token.as_bytes());
        *feature_counts.entry(tok_hash).or_insert(0) += 2;

        let chars: Vec<char> = token.chars().collect();
        if chars.len() >= 3 {
            let mut padded = Vec::with_capacity(chars.len() + 2);
            padded.push('^');
            padded.extend_from_slice(&chars);
            padded.push('$');

            for n in [3usize, 4usize] {
                if padded.len() >= n {
                    for win in padded.windows(n) {
                        let ngram: String = win.iter().collect();
                        let ng_hash = fnv1a_64(b"ng:", ngram.as_bytes());
                        *feature_counts.entry(ng_hash).or_insert(0) += 1;
                    }
                }
            }
        }
    }

    let mut vec = vec![0.0_f32; dim];
    let mut touched_set = HashSet::new();
    for (hash, count) in feature_counts {
        let bucket = (hash as usize) % dim;
        let sign = if ((hash >> 63) & 1) == 0 {
            1.0_f32
        } else {
            -1.0_f32
        };
        let weight = 1.0_f32 + (count as f32).ln();
        vec[bucket] += sign * weight;
        touched_set.insert(bucket);
    }

    let mut touched: Vec<usize> = touched_set.into_iter().collect();
    touched.sort_unstable();
    (vec, touched)
}

fn l2_normalize(vec: &mut [f32]) {
    let norm_sq: f64 = vec.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
    let norm = norm_sq.sqrt();
    if norm <= f64::EPSILON {
        return;
    }
    let inv = (1.0 / norm) as f32;
    for v in vec.iter_mut() {
        *v *= inv;
    }
}

fn tokenize_words(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();

    for ch in input.chars() {
        if ch.is_alphanumeric() {
            if ch.is_uppercase()
                && !current.is_empty()
                && current
                    .chars()
                    .last()
                    .is_some_and(|prev| prev.is_lowercase())
            {
                tokens.push(std::mem::take(&mut current));
            }
            for lc in ch.to_lowercase() {
                current.push(lc);
            }
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn fnv1a_64(prefix: &[u8], bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;

    let mut hash = OFFSET_BASIS;
    for &b in prefix.iter().chain(bytes.iter()) {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embed_text_is_unit_normalized_and_deterministic() {
        let v1 = embed_text(
            "Kubernetes pod deployment with Helm charts",
            DEFAULT_EMBEDDING_DIM,
        );
        let v2 = embed_text(
            "Kubernetes pod deployment with Helm charts",
            DEFAULT_EMBEDDING_DIM,
        );
        assert_eq!(v1.len(), DEFAULT_EMBEDDING_DIM);
        assert_eq!(v1, v2);

        let norm_sq: f64 = v1.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
        assert!((norm_sq.sqrt() - 1.0).abs() < 1e-4);

        let empty = embed_text("   ", DEFAULT_EMBEDDING_DIM);
        assert_eq!(empty.len(), DEFAULT_EMBEDDING_DIM);
        assert!(empty.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn semantic_index_ranks_relevant_documents_highest() {
        let mut index = SemanticIndex::default();
        index.upsert_document(
            "postgres-migrations",
            "PostgreSQL database schema migration and SQL indexing guide",
        );
        index.upsert_document(
            "k8s-deploy",
            "Kubernetes cluster deployment, Helm charts, and pod autoscaling",
        );
        index.upsert_document(
            "rust-async",
            "Rust Tokio async tasks, channels, and Cargo workspace tips",
        );

        let results = index.search("postgresql sql migration", 3);
        assert!(!results.is_empty());
        assert_eq!(results[0].0, "postgres-migrations");
        assert!(results[0].1 > 0.2);

        assert!(index.remove_document("postgres-migrations"));
        assert!(!index.remove_document("postgres-migrations"));
        assert_eq!(index.len(), 2);
    }

    #[test]
    fn rrf_fuse_combines_multiple_rankings_and_deduplicates_within_list() {
        let fts_rank = vec![
            ("alpha".to_string(), 10.0),
            ("beta".to_string(), 8.0),
            ("alpha".to_string(), 1.0), // duplicate in same list should be ignored
        ];
        let vec_rank = vec![
            ("beta".to_string(), 0.95),
            ("gamma".to_string(), 0.80),
            ("alpha".to_string(), 0.70),
        ];

        let fused = rrf_fuse(&[fts_rank, vec_rank], 60.0);
        // beta: 1/(60+2) + 1/(60+1) = 1/62 + 1/61
        // alpha: 1/(60+1) + 1/(60+3) = 1/61 + 1/63
        // beta > alpha > gamma
        assert_eq!(fused.len(), 3);
        assert_eq!(fused[0].0, "beta");
        assert_eq!(fused[1].0, "alpha");
        assert_eq!(fused[2].0, "gamma");
        assert!(fused[0].1 > fused[1].1);
        assert!(fused[1].1 > fused[2].1);
    }

    #[test]
    fn expand_synonyms_expands_curated_developer_terms() {
        let db_expanded = expand_synonyms("db");
        assert_eq!(db_expanded[0], "db");
        assert!(db_expanded.contains(&"database".to_string()));
        assert!(db_expanded.contains(&"sql".to_string()));

        let multi = expand_synonyms("k8s auth test");
        assert!(multi.contains(&"kubernetes".to_string()));
        assert!(multi.contains(&"oauth".to_string()));
        assert!(multi.contains(&"jwt".to_string()));
        assert!(multi.contains(&"qa".to_string()));
        assert!(multi.contains(&"spec".to_string()));

        // No duplicates
        let unique: HashSet<&String> = multi.iter().collect();
        assert_eq!(unique.len(), multi.len());
    }

    #[test]
    fn frecency_tracker_decays_exponentially_by_half_life() {
        let mut tracker = FrecencyTracker::with_half_life_secs(100.0);
        tracker.record_usage("skill-a", 1000);
        tracker.record_usage("skill-a", 1000);
        tracker.record_usage("skill-b", 1100);

        // At t=1100: skill-a is 100s old (1 half-life -> 2 * 0.5 = 1.0), skill-b is fresh (1.0)
        let score_a = tracker.score("skill-a", 1100);
        let score_b = tracker.score("skill-b", 1100);
        assert!((score_a - 1.0).abs() < 1e-6);
        assert!((score_b - 1.0).abs() < 1e-6);

        // At t=1200: skill-a is 200s old (0.5), skill-b is 100s old (0.5)
        // Add another recent use to skill-b
        tracker.record_usage("skill-b", 1200);
        let top = tracker.top_k(1200, 2);
        assert_eq!(top[0].0, "skill-b");
        assert_eq!(top[1].0, "skill-a");
        assert!(top[0].1 > top[1].1);
        assert_eq!(tracker.score("missing", 1200), 0.0);
    }

    #[test]
    fn lru_skill_cache_evicts_least_recently_used() {
        let mut cache = LruSkillCache::new(2);
        cache.put("a", "# Skill A");
        cache.put("b", "# Skill B");
        assert_eq!(cache.len(), 2);

        // Touch "a" so "b" becomes least-recently used
        assert_eq!(cache.get("a"), Some("# Skill A"));

        // Inserting "c" should evict "b"
        cache.put("c", "# Skill C");
        assert_eq!(cache.len(), 2);
        assert!(cache.contains("a"));
        assert!(!cache.contains("b"));
        assert!(cache.contains("c"));

        // Update existing key without growing len
        cache.put("a", "# Skill A v2");
        assert_eq!(cache.peek("a"), Some("# Skill A v2"));
        assert_eq!(cache.remove("a"), Some("# Skill A v2".to_string()));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn auto_tag_content_extracts_relevant_domain_tags() {
        let tags = auto_tag_content(
            "Rust Cargo Workspace & PostgreSQL Guide",
            "Run cargo clippy and execute SQL queries against Postgres in Docker containers with pytest integration tests.",
        );
        assert!(tags.contains(&"rust".to_string()));
        assert!(tags.contains(&"database".to_string()));
        assert!(tags.contains(&"docker".to_string()));
        assert!(tags.contains(&"testing".to_string()));
        assert!(tags.contains(&"python".to_string()));
        assert!(tags.len() <= 8);

        let empty_tags = auto_tag_content("General Notes", "Nothing specific here.");
        assert!(empty_tags.is_empty());
    }
}
