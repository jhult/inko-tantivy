// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Tantivy FFI wrapper for The Email API
//
// This library provides a C ABI wrapper around Tantivy for use from Inko
// via FFI. It manages index lifecycle, document indexing, and searching.
//
// Usage:
// 1. Open or create an index with tantivy_index_open
// 2. Add documents with tantivy_index_add_doc
// 3. Search with tantivy_index_search
// 4. Commit changes with tantivy_index_commit
// 5. Close with tantivy_index_close

// Panic safety: every exported function wraps its body in `catch_ffi_panic`.
// Unwinding out of an `extern "C"` function aborts the process (Rust 1.71+), so
// panics are converted to `*error_out` values instead. This relies on the
// crate being built with the default `panic = "unwind"` strategy; with
// `panic = "abort"` panics still abort, but that is a build-wide choice.
//
// All extern "C" functions in this FFI layer are inherently unsafe due to
// raw pointer handling. Each function includes detailed # Safety and
// # Memory Ownership documentation. The clippy warning is suppressed to
// avoid repetitive documentation since all functions share the same pattern.
#![allow(clippy::missing_safety_doc)]

use libc::{c_char, c_int, size_t};
use std::ffi::{CStr, CString};
use std::path::Path;
use std::slice;
use std::sync::LazyLock;
use tantivy::{
    aggregation::{
        agg_req::{Aggregation, AggregationVariants, Aggregations},
        agg_result::{AggregationResult, AggregationResults, BucketResult},
        bucket::TermsAggregation,
        AggregationCollector, Key,
    },
    collector::{Count, DocSetCollector, TopDocs},
    query::{BooleanQuery, PhrasePrefixQuery, QueryParser},
    schema::IndexRecordOption,
    schema::*,
    tokenizer::RAW_TOKENIZER_NAME,
    DocAddress, Index, IndexReader, IndexWriter, ReloadPolicy, Searcher,
};

// C ABI struct layouts shared with build.rs (single source of truth).
include!("ffi_layout.rs");

// Default search fields - single source of truth for field names
const DEFAULT_SEARCH_FIELD_SUBJECT: &str = "subject";
const DEFAULT_SEARCH_FIELD_BODY: &str = "body";

// Security limits to prevent resource exhaustion
// IMPORTANT: These values must be kept in sync with src/input_validation.inko
// When modifying these, update the corresponding constants in Inko.
const MAX_FIELDS_PER_DOCUMENT: usize = 1000;
const MAX_FIELD_VALUE_LENGTH: usize = 10 * 1024 * 1024; // 10MB per field
const MAX_QUERY_LENGTH: usize = 10 * 1024; // 10KB query string
const MAX_SEARCH_LIMIT: usize = 10000; // Maximum results per search
const MAX_DOC_ID_LENGTH: usize = 1024; // Must match src/input_validation.inko

// Maximum number of document IDs accepted by the batch get/delete APIs.
const MAX_BATCH_DOCS: usize = MAX_SEARCH_LIMIT;

// Upper bound on the number of matching documents scanned by the fallback
// aggregation path (used for fields that are not fast fields).
const MAX_AGGREGATION_DOCS: usize = 1_000_000;

// Tantivy stores documents in 16KB decompressed blocks. The Inko-side reader
// memory budget is translated into a doc-store cache size (in blocks).
const DOC_STORE_BLOCK_SIZE: usize = 16 * 1024;
const DEFAULT_DOC_STORE_CACHE_BLOCKS: usize = 100;

// Configuration bounds enforced by the FFI layer.
//
// The Inko bindings validate these before calling in, but `tantivy_index_open`
// is a public C ABI: a direct C caller may bypass that validation, so the same
// bounds are enforced here. Keep the values in sync with `src/tantivy/types.inko`.
const MIN_WRITER_MEMORY_BUDGET: usize = 25_000_000; // 25MB
const MAX_WRITER_MEMORY_BUDGET: usize = 50_000_000_000; // 50GB
const MIN_WRITER_MEMORY_PER_THREAD: usize = 15_000_000; // 15MB
const MAX_NUM_THREADS: usize = 64;
const MAX_READER_MEMORY_BUDGET: usize = 10_000_000_000; // 10GB

// Opaque pointer types for FFI
// The `index` field is required for Tantivy operations but is accessed via the cached query_parser
#[allow(dead_code)]
pub struct TantivyIndexWrapper {
    index: Index,
    reader: IndexReader,
    writer: IndexWriter,
    schema: Schema,
    // Resolved once when the index is opened; never empty for a usable schema.
    // For the email schema this contains subject/body, for custom schemas the
    // configured `default_search_fields`, falling back to all indexed text fields.
    default_search_fields: Vec<Field>,
    // Cache QueryParser to avoid recreation on every search operation
    // Safe to cache since schema is immutable after index creation
    query_parser: QueryParser,
    // True when documents were added or deleted since the last commit/rollback.
    // Used to decide whether close() needs to commit before releasing the index.
    pending_changes: bool,
}

// Resolve the fields used by the cached QueryParser.
//
// Resolution order:
// 1. Fields explicitly listed in the schema JSON's `default_search_fields`.
// 2. The email schema's subject/body fields.
// 3. Every indexed text field in the schema.
//
// A non-empty list must resolve completely: silently broadening the search
// because one configured field is missing hides configuration mistakes.
fn resolve_default_search_fields(
    schema: &Schema,
    requested: &[String],
) -> Result<Vec<Field>, String> {
    if !requested.is_empty() {
        let mut fields = Vec::with_capacity(requested.len());
        let mut missing = Vec::new();

        for name in requested {
            match schema.get_field(name) {
                Ok(field) => fields.push(field),
                Err(_) => missing.push(name.as_str()),
            }
        }

        if !missing.is_empty() {
            return Err(format!(
                "default_search_fields contains fields that are not present in the index schema: \
                 {}. Remove them from the configuration or open an index that has those fields.",
                missing.join(", ")
            ));
        }

        return Ok(fields);
    }

    let mut fields: Vec<Field> = Vec::new();

    // Only use the email-schema fallback when both subject and body are
    // present; a custom schema may happen to define one of those names.
    if let (Ok(subject), Ok(body)) = (
        schema.get_field(DEFAULT_SEARCH_FIELD_SUBJECT),
        schema.get_field(DEFAULT_SEARCH_FIELD_BODY),
    ) {
        fields = vec![subject, body];
    }

    if fields.is_empty() {
        fields = schema
            .fields()
            .filter(|(_, entry)| {
                entry.is_indexed() && matches!(entry.field_type(), FieldType::Str(_))
            })
            .map(|(field, _)| field)
            .collect();
    }

    Ok(fields)
}

// Schema configuration structures for JSON parsing
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SchemaConfig {
    fields: Vec<FieldConfig>,
    #[serde(default)]
    default_search_fields: Vec<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FieldConfig {
    name: String,
    #[serde(rename = "type")]
    field_type: String,
    #[serde(default = "default_true")]
    indexed: bool,
    #[serde(default = "default_true")]
    stored: bool,
    // Store the value in the columnar fast-field store. Defaults to true for
    // exact-match (string and numeric) fields and false for full-text fields,
    // where a raw copy of the whole value would bloat the index.
    #[serde(default)]
    fast: Option<bool>,
}

fn default_true() -> bool {
    true
}

// Build text options. When `fast` is set, add a raw fast field so terms
// aggregations can use the efficient fast-field path. The fast-field tokenizer
// is independent from the tokenizer used for the inverted index.
//
// Full-text fields default to no fast field: the raw fast field would store a
// second, untokenized copy of the entire value (a 10MB body, for example).
fn text_field_options(
    indexed: bool,
    stored: bool,
    indexing: TextOptions,
    fast: bool,
) -> TextOptions {
    let mut options = TextOptions::default();

    if stored {
        options = options | STORED;
    }

    if indexed {
        options = options | indexing;
    }

    if fast {
        options.set_fast(RAW_TOKENIZER_NAME)
    } else {
        options
    }
}

fn numeric_field_options(indexed: bool, stored: bool, fast: bool) -> NumericOptions {
    let mut options = NumericOptions::default();

    if indexed {
        options = options.set_indexed();
    }

    if stored {
        options = options.set_stored();
    }

    if fast {
        options.set_fast()
    } else {
        options
    }
}

const MAX_SCHEMA_FIELDS: usize = 100;

static FIELD_NAME_REGEX: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^[a-zA-Z_][a-zA-Z0-9_]*$").expect("Invalid field name regex pattern")
});

fn validate_field_name(name: &str) -> Result<(), String> {
    if !FIELD_NAME_REGEX.is_match(name) {
        return Err(format!(
            "Invalid field name '{}': must start with a letter or underscore and contain only letters, numbers, and underscores",
            name
        ));
    }

    Ok(())
}

// Validate the schema's document-ID field.
//
// The wrapper stores each document's ID in a field named "id" and uses it for
// get_doc, delete and every search hit. Without an indexed, stored text field
// named "id", IDs are silently dropped and searches return no results.
fn validate_id_field(schema: &Schema) -> Result<(), String> {
    let field = schema.get_field("id").map_err(|_| {
        "Schema must contain a field named 'id' to store document IDs; add \
         {\"name\": \"id\", \"type\": \"string\", \"indexed\": true, \"stored\": true} \
         to the schema's fields"
            .to_string()
    })?;

    match schema.get_field_entry(field).field_type() {
        FieldType::Str(options) => {
            if options.get_indexing_options().is_none() {
                return Err(
                    "Schema field 'id' must be indexed so documents can be looked up and deleted by ID"
                        .to_string(),
                );
            }

            if !options.is_stored() {
                return Err(
                    "Schema field 'id' must be stored so documents can report their ID".to_string()
                );
            }

            Ok(())
        }
        other => Err(format!(
            "Schema field 'id' must be a text field (\"string\" or \"text\"), found {:?}",
            other
        )),
    }
}

fn build_schema_from_json(json_str: &str) -> Result<(Schema, Vec<String>), String> {
    let config: SchemaConfig = serde_json::from_str(json_str)
        .map_err(|e| format!("Failed to parse schema JSON: {}", e))?;

    if config.fields.is_empty() {
        return Err("Schema must define at least one field".to_string());
    }

    if config.fields.len() > MAX_SCHEMA_FIELDS {
        return Err(format!(
            "Too many fields in schema: {} exceeds maximum of {}",
            config.fields.len(),
            MAX_SCHEMA_FIELDS
        ));
    }

    let mut schema_builder = Schema::builder();
    let mut field_names: std::collections::HashSet<String> = std::collections::HashSet::new();

    for field in &config.fields {
        validate_field_name(&field.name)?;

        if field_names.contains(&field.name) {
            return Err(format!("Duplicate field name: {}", field.name));
        }
        field_names.insert(field.name.clone());

        match field.field_type.as_str() {
            "text" => {
                // Full-text values are not duplicated into the fast-field
                // store unless the schema explicitly opts in.
                schema_builder.add_text_field(
                    &field.name,
                    text_field_options(
                        field.indexed,
                        field.stored,
                        TEXT,
                        field.fast.unwrap_or(false),
                    ),
                );
            }
            "string" => {
                schema_builder.add_text_field(
                    &field.name,
                    text_field_options(
                        field.indexed,
                        field.stored,
                        STRING,
                        field.fast.unwrap_or(true),
                    ),
                );
            }
            "u64" => {
                schema_builder.add_u64_field(
                    &field.name,
                    numeric_field_options(field.indexed, field.stored, field.fast.unwrap_or(true)),
                );
            }
            "i64" => {
                schema_builder.add_i64_field(
                    &field.name,
                    numeric_field_options(field.indexed, field.stored, field.fast.unwrap_or(true)),
                );
            }
            "f64" => {
                schema_builder.add_f64_field(
                    &field.name,
                    numeric_field_options(field.indexed, field.stored, field.fast.unwrap_or(true)),
                );
            }
            "bool" => {
                schema_builder.add_bool_field(
                    &field.name,
                    numeric_field_options(field.indexed, field.stored, field.fast.unwrap_or(true)),
                );
            }
            _ => {
                return Err(format!(
                    "Unknown field type: {}. Allowed types: text, string, u64, i64, f64, bool",
                    field.field_type
                ));
            }
        }
    }

    let schema = schema_builder.build();
    validate_id_field(&schema)?;

    if !config.default_search_fields.is_empty() {
        for field_name in &config.default_search_fields {
            if !field_names.contains(field_name) {
                return Err(format!(
                    "Default search field '{}' is not defined in schema",
                    field_name
                ));
            }
        }
    }

    let default_fields =
        if config.default_search_fields.is_empty() { vec![] } else { config.default_search_fields };

    Ok((schema, default_fields))
}

// Schema definition for emails (default schema)
fn email_schema() -> Schema {
    let mut schema_builder = Schema::builder();

    let exact_text = || text_field_options(true, true, STRING, true);
    let searchable_text = || text_field_options(true, true, TEXT, false);
    let numeric = || numeric_field_options(true, true, true);

    // Primary key and identification
    schema_builder.add_text_field("id", exact_text());
    schema_builder.add_text_field("account_id", exact_text());
    schema_builder.add_text_field("mailbox", exact_text());
    schema_builder.add_text_field("message_id", exact_text());

    // Full-text searchable fields (default search fields)
    schema_builder.add_text_field(DEFAULT_SEARCH_FIELD_SUBJECT, searchable_text());
    schema_builder.add_text_field(DEFAULT_SEARCH_FIELD_BODY, searchable_text());

    // Email metadata
    schema_builder.add_text_field("from", exact_text());
    schema_builder.add_text_field("to", exact_text());
    schema_builder.add_text_field("cc", exact_text());

    // Date and size for range queries
    schema_builder.add_u64_field("date", numeric());
    schema_builder.add_u64_field("size", numeric());

    // Flags and labels (faceted)
    schema_builder.add_text_field("flags", exact_text());
    schema_builder.add_text_field("labels", exact_text());

    // Threading support
    schema_builder.add_text_field("thread_id", exact_text());
    schema_builder.add_text_field("in_reply_to", exact_text());
    schema_builder.add_text_field("references", searchable_text());

    // Attachments
    schema_builder.add_text_field("attachments", exact_text());

    schema_builder.build()
}

// Helper: Convert C string to Rust String
unsafe fn c_str_to_string(ptr: *const c_char) -> Result<String, &'static str> {
    if ptr.is_null() {
        Ok(String::new())
    } else {
        CStr::from_ptr(ptr).to_str().map(|s| s.to_string()).map_err(|_| "Invalid UTF-8 in C string")
    }
}

// Helper: Validate the configuration supplied to `tantivy_index_open`.
//
// `num_threads`, `writer_memory_budget_bytes`, and `reader_memory_budget_bytes`
// arrive from the C caller and must not be trusted: an enormous thread count
// causes a thread-spawn DoS, and a tiny writer budget makes Tantivy fail
// mid-operation. Return a descriptive error instead.
fn validate_open_config(
    num_threads: usize,
    writer_memory_budget: usize,
    reader_memory_budget: usize,
) -> Result<(), String> {
    if !(1..=MAX_NUM_THREADS).contains(&num_threads) {
        return Err(format!(
            "num_threads must be between 1 and {}, got {}",
            MAX_NUM_THREADS, num_threads
        ));
    }

    if !(MIN_WRITER_MEMORY_BUDGET..=MAX_WRITER_MEMORY_BUDGET).contains(&writer_memory_budget) {
        return Err(format!(
            "writer_memory_budget_bytes must be between {} and {} bytes, got {}",
            MIN_WRITER_MEMORY_BUDGET, MAX_WRITER_MEMORY_BUDGET, writer_memory_budget
        ));
    }

    // Tantivy splits the writer budget evenly across the writer threads and
    // requires at least 15MB per thread.
    let per_thread = writer_memory_budget / num_threads;

    if per_thread < MIN_WRITER_MEMORY_PER_THREAD {
        return Err(format!(
            "writer_memory_budget_bytes ({}) divided by num_threads ({}) leaves {} bytes per thread; at least {} bytes per writer thread are required. Increase the budget to at least {} bytes or reduce num_threads",
            writer_memory_budget,
            num_threads,
            per_thread,
            MIN_WRITER_MEMORY_PER_THREAD,
            num_threads.saturating_mul(MIN_WRITER_MEMORY_PER_THREAD)
        ));
    }

    if reader_memory_budget > MAX_READER_MEMORY_BUDGET {
        return Err(format!(
            "reader_memory_budget_bytes must be at most {} bytes, got {}",
            MAX_READER_MEMORY_BUDGET, reader_memory_budget
        ));
    }

    Ok(())
}

// Helper: Validate a document ID before indexing it
fn validate_doc_id(doc_id: &str) -> Result<(), String> {
    if doc_id.is_empty() {
        return Err("doc_id cannot be empty".to_string());
    }

    if doc_id.len() > MAX_DOC_ID_LENGTH {
        return Err(format!(
            "doc_id too long: {} bytes exceeds maximum of {} bytes",
            doc_id.len(),
            MAX_DOC_ID_LENGTH
        ));
    }

    Ok(())
}

// Helper: Convert Rust String to allocated C string
// Returns null pointer if string contains null bytes
fn string_to_c_string(s: &str) -> *mut c_char {
    match CString::new(s) {
        Ok(c_str) => c_str.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

// Helper: Add a field to a document with proper type handling
// Returns Ok(()) on success, Err(error_message) on failure
// doc_index is used for error messages in batch operations (None for single doc)
fn add_field_to_doc(
    doc: &mut tantivy::TantivyDocument,
    schema: &Schema,
    key: &str,
    value: &str,
    doc_index: Option<usize>,
) -> Result<(), String> {
    let field_entry = match schema.get_field(key) {
        Ok(f) => f,
        // Skip fields not present in the schema. This is intentional: callers
        // may pass extra fields (e.g. application metadata) that aren't indexed.
        // The caller receives Ok(()); any data in the unknown field is simply not
        // stored. Verify field names if missing indexed data is unexpected.
        Err(_) => return Ok(()),
    };

    let field_type = schema.get_field_entry(field_entry);
    let doc_prefix = doc_index.map_or(String::new(), |i| format!("Document {}: ", i));

    match field_type.field_type() {
        FieldType::Str(_) => {
            doc.add_text(field_entry, value);
        }
        FieldType::U64(_) => match value.parse::<u64>() {
            Ok(num) => doc.add_u64(field_entry, num),
            Err(_) => {
                return Err(format!(
                    "{}field '{}' expects u64 but value '{}' is not a valid unsigned integer",
                    doc_prefix,
                    key,
                    redact_value(value)
                ));
            }
        },
        FieldType::I64(_) => match value.parse::<i64>() {
            Ok(num) => doc.add_i64(field_entry, num),
            Err(_) => {
                return Err(format!(
                    "{}field '{}' expects i64 but value '{}' is not a valid signed integer",
                    doc_prefix,
                    key,
                    redact_value(value)
                ));
            }
        },
        FieldType::F64(_) => match value.parse::<f64>() {
            Ok(num) => doc.add_f64(field_entry, num),
            Err(_) => {
                return Err(format!(
                    "{}field '{}' expects f64 but value '{}' is not a valid floating point number",
                    doc_prefix,
                    key,
                    redact_value(value)
                ));
            }
        },
        FieldType::Bool(_) => match value.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => doc.add_bool(field_entry, true),
            "false" | "0" => doc.add_bool(field_entry, false),
            _ => {
                return Err(format!(
                    "{}field '{}' expects bool (true/false) but value '{}' is not a valid boolean",
                    doc_prefix,
                    key,
                    redact_value(value)
                ));
            }
        },
        unsupported_type => {
            if error_logging_enabled() {
                eprintln!(
                    "Warning: Unsupported field type {:?} for field '{}', skipping",
                    unsupported_type, key
                );
            }
        }
    }

    Ok(())
}

// Helper: Sanitize error messages to remove filesystem paths.
//
// Recognizes POSIX absolute paths (`/var/lib/index`), Windows drive paths
// (`C:\Users\alice\index`, `C:/Users/alice/index`) and UNC paths
// (`\\server\share\dir`). A leading separator only starts a path when it
// begins a token, so text such as `HTTP/2` or `and/or` is left untouched.
fn sanitize_error_message(msg: &str) -> String {
    if !SANITIZE_ERRORS {
        return msg.to_string();
    }

    let chars: Vec<char> = msg.chars().collect();
    let mut result = String::with_capacity(msg.len());
    let mut i = 0;

    while i < chars.len() {
        if is_path_token_start(&chars, i) {
            if let Some(end) = find_path_end(&chars, i) {
                result.push_str("<path>");
                i = end;
                continue;
            }
        }

        result.push(chars[i]);
        i += 1;
    }

    result
}

// A path may only start at the beginning of the message or after a character
// that cannot be part of a path token.
fn is_path_token_start(chars: &[char], index: usize) -> bool {
    if index == 0 {
        return true;
    }

    matches!(chars[index - 1], c if c.is_whitespace())
        || matches!(
            chars[index - 1],
            '"' | '\'' | '`' | '(' | '[' | '{' | '<' | '=' | ',' | ';' | ':'
        )
}

// Stop scanning a path at characters that terminate a token in an error message.
fn is_path_terminator(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';' | ':'
        )
}

// Trim punctuation that is more likely to belong to the surrounding sentence
// than to the path itself (for example the trailing dot in "at /tmp/index.").
fn trim_path_token(chars: &[char]) -> &[char] {
    let mut end = chars.len();
    while end > 0 && matches!(chars[end - 1], '.' | ',' | ';' | ':' | '!' | '?') {
        end -= 1;
    }
    &chars[..end]
}

// Returns the exclusive end index of the path starting at `start`, or `None`
// when the token does not look like a filesystem path.
fn find_path_end(chars: &[char], start: usize) -> Option<usize> {
    let first = chars[start];

    let (is_windows, is_unc) = if first == '/' {
        (false, false)
    } else if first == '\\' && chars.get(start + 1) == Some(&'\\') {
        (true, true)
    } else if first.is_ascii_alphabetic()
        && chars.get(start + 1) == Some(&':')
        && matches!(chars.get(start + 2), Some('\\') | Some('/'))
    {
        (true, false)
    } else {
        return None;
    };

    // The drive prefix (`C:`) contains a colon, which normally terminates a
    // path token, so it must be skipped before scanning for terminators.
    let mut end = if is_windows && !is_unc { start + 3 } else { start };
    while end < chars.len() && !is_path_terminator(chars[end]) {
        end += 1;
    }

    let token = trim_path_token(&chars[start..end]);
    end = start + token.len();

    let token_len = token.len();
    let is_plausible = if is_unc {
        // \\server\share
        token_len > 2
    } else if is_windows {
        // C:\x
        token_len > 3
    } else {
        // /x or /var/lib/index, but not a lone separator.
        token_len > 1 && token.iter().skip(1).any(|&c| !c.is_whitespace())
    };

    if is_plausible {
        Some(end)
    } else {
        None
    }
}

// Compile-time flag for error sanitization
// Debug builds: No sanitization, full information available
// Release builds: Sanitized for production security
#[cfg(debug_assertions)]
pub(crate) const SANITIZE_ERRORS: bool = false;

#[cfg(not(debug_assertions))]
pub(crate) const SANITIZE_ERRORS: bool = true;

// Maximum number of bytes of any single error message written to stderr.
// Prevents a single oversized field value or malformed query from flooding
// application logs.
const MAX_LOGGED_ERROR_LENGTH: usize = 4096;

// Maximum number of characters of a field value embedded in an error message.
// The raw value can be up to MAX_FIELD_VALUE_LENGTH (10MB); echoing it into an
// error (and therefore into logs) would leak document content and enable log
// flooding.
const MAX_VALUE_IN_ERROR_MESSAGE: usize = 64;

// Helper: Check if error logging is enabled.
//
// Error messages can embed caller data (field values, query fragments), so
// logging is opt-in in release builds: set TANTIVY_LOG_ERRORS=1 to enable it.
// Debug builds log by default, and TANTIVY_LOG_ERRORS=0 disables logging in
// either profile.
fn error_logging_enabled() -> bool {
    match std::env::var("TANTIVY_LOG_ERRORS") {
        Ok(value) => value != "0",
        Err(_) => cfg!(debug_assertions),
    }
}

// Maximum number of characters of a parser error detail included in an error
// message. Parser errors may quote part of the query.
const MAX_PARSER_ERROR_DETAIL: usize = 256;

// Helper: Truncate a value for safe inclusion in an error message.
//
// Values up to `max_chars` characters are returned unchanged; longer values are
// cut off with an ellipsis and their byte length so callers can still debug
// type mismatches without leaking the whole document.
fn truncate_for_message(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();

    if chars.next().is_some() {
        format!("{}... ({} bytes total)", prefix, value.len())
    } else {
        prefix
    }
}

// Helper: Truncate a field value for safe inclusion in an error message.
fn redact_value(value: &str) -> String {
    truncate_for_message(value, MAX_VALUE_IN_ERROR_MESSAGE)
}

// Helper: Truncate an error message before logging it, without splitting a
// UTF-8 code point.
fn truncate_for_log(msg: &str) -> String {
    if msg.len() <= MAX_LOGGED_ERROR_LENGTH {
        return msg.to_string();
    }

    let end = msg
        .char_indices()
        .take_while(|(index, _)| *index < MAX_LOGGED_ERROR_LENGTH)
        .last()
        .map(|(index, ch)| index + ch.len_utf8())
        .unwrap_or(0);

    format!("{}... [truncated, {} bytes total]", &msg[..end], msg.len())
}

// Helper: Create error message C string with fallback
pub(crate) fn create_error_string(msg: &str) -> *mut c_char {
    // Log full error to stderr for debugging (captured in logs/CI).
    // Disabled by default in release builds; see error_logging_enabled.
    if error_logging_enabled() {
        eprintln!("[TANTIVY_ERROR] {}", truncate_for_log(msg));
    }

    // Sanitize for user-facing messages in release builds
    let user_msg = if SANITIZE_ERRORS { sanitize_error_message(msg) } else { msg.to_string() };

    match CString::new(user_msg.as_str()) {
        Ok(c_str) => c_str.into_raw(),
        Err(_) => {
            if error_logging_enabled() {
                eprintln!("[TANTIVY_ERROR] Failed to create error string, contained null bytes");
            }
            let cleaned = user_msg.replace('\0', "");
            CString::new(cleaned)
                .unwrap_or_else(|_| {
                    if error_logging_enabled() {
                        eprintln!("[TANTIVY_ERROR] Failed to create error string after cleaning");
                    }
                    CString::new("Error message contains invalid characters").unwrap()
                })
                .into_raw()
        }
    }
}

// Extract a human-readable message from a panic payload.
fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic".to_string()
    }
}

// Run `body` and convert any panic into an error string.
//
// Since Rust 1.71 unwinding out of an `extern "C"` function aborts the
// process, so every exported entry point routes its body through this helper.
// The panic payload becomes `*error_out` (when non-NULL), and `fallback` is
// returned to the C caller. `fallback` must be the error value for the calling
// function (a null pointer or `-1`).
//
// # Safety
// `error_out`, when non-NULL, must point to valid writable storage.
unsafe fn catch_ffi_panic<T>(
    error_out: *mut *mut c_char,
    fallback: T,
    body: impl FnOnce() -> T,
) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(value) => value,
        Err(payload) => {
            let message = panic_payload_message(payload.as_ref());

            if error_logging_enabled() {
                eprintln!("[TANTIVY_ERROR] panic at FFI boundary: {}", truncate_for_log(&message));
            }

            if error_out.is_null() {
                eprintln!("[TANTIVY_FFI] panic at FFI boundary with NULL error_out");
            } else {
                *error_out = create_error_string(&format!("Internal error: {message}"));
            }

            fallback
        }
    }
}

// Helper: Parse a user query and surface any parse errors to the caller.
//
// Tantivy's lenient parser returns a best-effort query plus a list of errors
// (unknown fields, malformed syntax, range queries without a field, ...).
// Treating those errors as "no matches" makes typos indistinguishable from an
// empty index, so every query entry point rejects queries with parse errors.
// The error message intentionally omits the query text to avoid echoing user
// data into logs.
fn parse_query_or_error(
    query_parser: &QueryParser,
    query_str: &str,
) -> Result<Box<dyn tantivy::query::Query>, String> {
    let (parsed_query, errors) = query_parser.parse_query_lenient(query_str);

    if errors.is_empty() {
        return Ok(parsed_query);
    }

    let mut message = format!(
        "Invalid query: {}",
        truncate_for_message(&errors[0].to_string(), MAX_PARSER_ERROR_DETAIL)
    );
    if errors.len() > 1 {
        message.push_str(&format!(" ({} more parse errors)", errors.len() - 1));
    }
    Err(message)
}

// Helper: Safely transfer ownership of a Vec to C as a boxed slice.
//
// A boxed slice carries exactly the length that the caller receives, so it can
// be reconstructed safely in the corresponding free function. Reconstructing a
// `Vec` from `(ptr, len)` with `Vec::from_raw_parts(ptr, len, len)` would be
// undefined behavior whenever the original capacity exceeded its length.
//
// The caller MUST call the corresponding free function to avoid memory leaks.
fn vec_into_raw_parts<T>(vec: Vec<T>) -> (*mut T, usize) {
    let boxed: Box<[T]> = vec.into_boxed_slice();
    let len = boxed.len();
    let ptr = Box::into_raw(boxed) as *mut T;
    (ptr, len)
}

// Helper: Free a slice previously created by `vec_into_raw_parts`
//
// # Safety
// `ptr` must come from `vec_into_raw_parts` and `len` must be the length it
// returned. Element contents must be freed by the caller before this runs.
unsafe fn free_boxed_slice<T>(ptr: *mut T, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }

    drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)));
}

// Resolve the first value of a text fast field for one hit without
// decompressing the stored document.
//
// The ID field of new indexes is a raw fast field, so this reads the value from
// the columnar store instead of the document store. That matters for wide
// documents (a 10MB body) where `searcher.doc` would decompress the entire
// document just to read the ID.
//
// `None` means the field is not available as a fast field (for example an index
// created by an older version), and the caller should fall back to
// `stored_field_first_str`.
//
// Columns are cached per segment: opening a column decodes its dictionary, and
// a single page of results routinely touches thousands of hits from the same
// segment. The cache is keyed by segment only, so each cache must be used for
// exactly one `field_name`.
fn fast_field_first_str(
    searcher: &Searcher,
    columns: &mut std::collections::HashMap<u32, Option<tantivy::columnar::StrColumn>>,
    field_name: &str,
    address: DocAddress,
) -> Option<String> {
    let column = columns
        .entry(address.segment_ord)
        .or_insert_with(|| {
            searcher
                .segment_reader(address.segment_ord)
                .fast_fields()
                .str(field_name)
                .ok()
                .flatten()
        })
        .as_ref()?;

    let term_ord = column.term_ords(address.doc_id).next()?;
    let mut value = String::new();

    match column.ord_to_str(term_ord, &mut value) {
        Ok(true) => Some(value),
        _ => None,
    }
}

// Read the first value of a text field for one hit from the stored document.
//
// Only used when the field is not available as a fast field.
fn stored_field_first_str(
    searcher: &Searcher,
    field: Field,
    address: DocAddress,
) -> Option<String> {
    let doc = searcher.doc::<tantivy::TantivyDocument>(address).ok()?;

    doc.get_first(field)?.as_str().map(|value| value.to_string())
}

// Convert a stored field value to JSON, preserving its native type.
fn doc_value_to_json(
    field_value: &tantivy::schema::document::CompactDocValue<'_>,
) -> Option<serde_json::Value> {
    if let Some(text) = field_value.as_str() {
        Some(serde_json::Value::String(text.to_string()))
    } else if let Some(num) = field_value.as_i64() {
        Some(serde_json::Value::Number(serde_json::Number::from(num)))
    } else if let Some(num) = field_value.as_u64() {
        Some(serde_json::Value::Number(serde_json::Number::from(num)))
    } else if let Some(num) = field_value.as_f64() {
        // f64 requires special handling for JSON
        Some(
            serde_json::Number::from_f64(num)
                .map(serde_json::Value::Number)
                .unwrap_or_else(|| serde_json::Value::String(num.to_string())),
        )
    } else {
        field_value.as_bool().map(serde_json::Value::Bool)
    }
}

// Render a stored field value as the string form used by aggregations.
fn doc_value_to_string(
    field_value: &tantivy::schema::document::CompactDocValue<'_>,
) -> Option<String> {
    match doc_value_to_json(field_value)? {
        serde_json::Value::String(text) => Some(text),
        other => Some(other.to_string()),
    }
}

// Helper: Convert a Tantivy document to a JSON Value
//
// Extracts all stored fields and preserves their native types (numbers, strings,
// bools). Only document fields are emitted: relevance scores live on
// TantivyResult and must not be mixed into the document map, otherwise they
// would overwrite a user field named "score".
fn document_to_json_map(
    doc: &tantivy::TantivyDocument,
    schema: &Schema,
) -> serde_json::Map<String, serde_json::Value> {
    let mut json_map = serde_json::Map::new();

    // Extract all stored fields from the document, preserving types. Tantivy
    // documents are multi-valued, so emit an array when a field is stored more
    // than once; single-valued fields stay scalars for backwards compatibility.
    for field in schema.fields() {
        let (field, _entry) = field;
        let field_name = schema.get_field_name(field);

        let values: Vec<serde_json::Value> =
            doc.get_all(field).filter_map(|value| doc_value_to_json(&value)).collect();

        match values.len() {
            0 => {}
            1 => {
                if let Some(value) = values.into_iter().next() {
                    json_map.insert(field_name.to_string(), value);
                }
            }
            _ => {
                json_map.insert(field_name.to_string(), serde_json::Value::Array(values));
            }
        }
    }

    json_map
}

// Convert a terms-aggregation bucket key into the string form used by the FFI.
fn aggregation_key_from_bucket(bucket: &tantivy::aggregation::agg_result::BucketEntry) -> String {
    if let Some(text) = &bucket.key_as_string {
        return text.clone();
    }

    match &bucket.key {
        Key::Str(value) => value.clone(),
        Key::I64(value) => value.to_string(),
        Key::U64(value) => value.to_string(),
        Key::F64(value) => value.to_string(),
    }
}

// Aggregate terms using Tantivy's fast-field terms aggregation.
//
// This path is used when the field is configured as a fast field. It is exact
// across segments and counts multi-valued fields correctly.
fn aggregate_terms_fast(
    searcher: &Searcher,
    query: &dyn tantivy::query::Query,
    field_name: &str,
    limit: usize,
) -> tantivy::Result<Vec<(String, u64)>> {
    let limit_u32 = limit.min(u32::MAX as usize) as u32;

    let terms = TermsAggregation {
        field: field_name.to_string(),
        size: Some(limit_u32),
        segment_size: Some(limit_u32.saturating_mul(2)),
        ..Default::default()
    };

    let mut aggs = Aggregations::default();
    aggs.insert(
        "terms".to_string(),
        Aggregation {
            agg: AggregationVariants::Terms(terms),
            sub_aggregation: Aggregations::default(),
        },
    );

    let collector = AggregationCollector::from_aggs(aggs, Default::default());
    let results: AggregationResults = searcher.search(query, &collector)?;

    let mut output = Vec::new();

    if let Some(AggregationResult::BucketResult(BucketResult::Terms { buckets, .. })) =
        results.0.get("terms")
    {
        output.reserve(buckets.len());

        for bucket in buckets {
            output.push((aggregation_key_from_bucket(bucket), bucket.doc_count));
        }
    }

    Ok(output)
}

// Reject aggregations whose match count exceeds MAX_AGGREGATION_DOCS.
fn check_aggregation_doc_limit(match_count: usize) -> tantivy::Result<()> {
    if match_count > MAX_AGGREGATION_DOCS {
        return Err(tantivy::TantivyError::InvalidArgument(format!(
            "Aggregation matched {} documents, exceeding the maximum of {}",
            match_count, MAX_AGGREGATION_DOCS
        )));
    }

    Ok(())
}

// Aggregate terms by scanning every matching document.
//
// This fallback is used for fields that are not fast fields (including indexes
// created before fast fields were enabled). It counts all matching documents and
// all values of multi-valued fields, rather than only the top-N scored docs.
fn aggregate_terms_scan(
    searcher: &Searcher,
    query: &dyn tantivy::query::Query,
    field: Field,
    limit: usize,
) -> tantivy::Result<Vec<(String, u64)>> {
    // Enforce the cap before materializing the doc set. `DocSetCollector`
    // allocates an entry per matching document, so checking after collecting
    // would still hold an arbitrarily large set in memory.
    let match_count = searcher.search(query, &Count)?;

    check_aggregation_doc_limit(match_count)?;

    let docs = searcher.search(query, &DocSetCollector)?;
    let mut counter: std::collections::HashMap<String, u64> = std::collections::HashMap::new();

    for address in docs {
        let doc = searcher.doc::<tantivy::TantivyDocument>(address)?;

        for value in doc.get_all(field) {
            if let Some(key) = doc_value_to_string(&value) {
                *counter.entry(key).or_insert(0) += 1;
            }
        }
    }

    let mut results: Vec<(String, u64)> = counter.into_iter().collect();
    results.sort_by_key(|entry| std::cmp::Reverse(entry.1));

    if limit > 0 && results.len() > limit {
        results.truncate(limit);
    }

    Ok(results)
}

// Open or create a Tantivy index
//
// # Safety
// The caller must ensure:
// - `config` is a valid pointer to a TantivyConfig struct
// - `error_out` is a valid, non-null pointer to a pointer where an error can be stored
// - Returned pointer must be freed by calling tantivy_index_close
//
// Undefined behavior if:
// - `config` is NULL or points to invalid memory
// - `error_out` is NULL
//
// # Memory Ownership
// - Returns: *mut TantivyIndexWrapper (owned by caller, must free with tantivy_index_close)
// - Borrows: *const TantivyConfig (not freed by this function)
// - Borrows: config.index_path string (not freed by this function)
// - Borrows: config.schema_json string if present (not freed by this function)
// - Allocates: error_out on error (owned by caller, must free with tantivy_error_free)
//
// # Usage
// 1. Create TantivyConfig with index_path and optional schema_json
// 2. Call this function to get index wrapper
// 3. Use the wrapper for all index operations
// 4. Call tantivy_index_close when done to free memory
#[no_mangle]
pub unsafe extern "C" fn tantivy_index_open(
    config: *const TantivyConfig,
    error_out: *mut *mut c_char,
) -> *mut TantivyIndexWrapper {
    catch_ffi_panic(error_out, std::ptr::null_mut(), || unsafe {
        tantivy_index_open_inner(config, error_out)
    })
}

unsafe fn tantivy_index_open_inner(
    config: *const TantivyConfig,
    error_out: *mut *mut c_char,
) -> *mut TantivyIndexWrapper {
    if error_out.is_null() {
        eprintln!("[TANTIVY_FFI] error_out is NULL in tantivy_index_open");
        return std::ptr::null_mut();
    }

    if config.is_null() {
        *error_out = create_error_string("Config is null");
        return std::ptr::null_mut();
    }

    let cfg = &*config;

    // Validate caller-supplied resource limits before doing any work. The Inko
    // bindings do this too, but the FFI is a public C ABI.
    if let Err(e) = validate_open_config(
        cfg.num_threads,
        cfg.writer_memory_budget_bytes,
        cfg.reader_memory_budget_bytes,
    ) {
        *error_out = create_error_string(&e);
        return std::ptr::null_mut();
    }

    let index_path = match c_str_to_string(cfg.index_path) {
        Ok(path) => path,
        Err(_) => {
            *error_out = create_error_string("Invalid index path");
            return std::ptr::null_mut();
        }
    };

    // Build schema from JSON config or use default email schema.
    //
    // The schema is only used when creating a new index. When an index already
    // exists on disk, its on-disk schema is authoritative: using a caller-supplied
    // schema that differs from the on-disk schema would make field lookups and
    // document decoding operate on a different schema than the index itself.
    let (requested_schema, default_field_names) = if cfg.schema_json.is_null() {
        // No explicit configuration: let resolve_default_search_fields pick the
        // email subject/body fields, or every indexed text field for an
        // on-disk custom schema.
        (None, Vec::new())
    } else {
        // Parse custom schema from JSON
        let schema_json_str = match c_str_to_string(cfg.schema_json) {
            Ok(s) => s,
            Err(_) => {
                *error_out = create_error_string("Invalid schema JSON string");
                return std::ptr::null_mut();
            }
        };

        match build_schema_from_json(&schema_json_str) {
            Ok((schema, defaults)) => (Some(schema), defaults),
            Err(e) => {
                *error_out = create_error_string(&e);
                return std::ptr::null_mut();
            }
        }
    };

    // Create directory if it doesn't exist
    let path = Path::new(&index_path);
    if !path.exists() {
        if let Err(e) = std::fs::create_dir_all(path) {
            *error_out = create_error_string(&format!("Failed to create directory: {}", e));
            return std::ptr::null_mut();
        }
    }

    // Open an existing index, or create a new one using the configured schema.
    let index = match Index::open_in_dir(path) {
        Ok(idx) => idx,
        Err(_) => {
            let schema = requested_schema.unwrap_or_else(email_schema);
            match Index::create_in_dir(path, schema) {
                Ok(idx) => idx,
                Err(e) => {
                    *error_out = create_error_string(&format!("Failed to create index: {}", e));
                    return std::ptr::null_mut();
                }
            }
        }
    };

    // Always use the schema stored with the index.
    let schema = index.schema();

    // The on-disk schema is authoritative for an existing index, so validate
    // it here even when the caller supplied a valid schema JSON.
    if let Err(e) = validate_id_field(&schema) {
        *error_out = create_error_string(&e);
        return std::ptr::null_mut();
    }

    // Translate the reader memory budget into a doc-store cache size. Tantivy
    // decompresses documents in 16KB blocks; the default cache is 100 blocks.
    let cache_blocks =
        (cfg.reader_memory_budget_bytes / DOC_STORE_BLOCK_SIZE).max(DEFAULT_DOC_STORE_CACHE_BLOCKS);

    let reader = match index
        .reader_builder()
        .reload_policy(ReloadPolicy::OnCommitWithDelay)
        .doc_store_cache_num_blocks(cache_blocks)
        .try_into()
    {
        Ok(r) => r,
        Err(e) => {
            *error_out = create_error_string(&format!("Failed to create reader: {}", e));
            return std::ptr::null_mut();
        }
    };

    // Create the writer using the configured thread count and memory budget.
    // `writer_with_num_threads` splits the budget evenly across threads.
    // `num_threads` was validated above.
    let num_threads = cfg.num_threads;
    let writer = match index.writer_with_num_threads(num_threads, cfg.writer_memory_budget_bytes) {
        Ok(w) => w,
        Err(e) => {
            *error_out = create_error_string(&format!("Failed to create writer: {}", e));
            return std::ptr::null_mut();
        }
    };

    // Resolve and cache the fields used for query parsing.
    let default_search_fields = match resolve_default_search_fields(&schema, &default_field_names) {
        Ok(fields) => fields,
        Err(e) => {
            *error_out = create_error_string(&e);
            return std::ptr::null_mut();
        }
    };

    // Cache QueryParser to avoid recreation on every search operation.
    // Safe to cache since schema is immutable after index creation.
    let query_parser = QueryParser::for_index(&index, default_search_fields.clone());

    let wrapper = TantivyIndexWrapper {
        index,
        reader,
        writer,
        schema,
        default_search_fields,
        query_parser,
        pending_changes: false,
    };

    Box::into_raw(Box::new(wrapper))
}

// Close a Tantivy index
//
// # Safety
// The caller must ensure:
// - `index` is a valid pointer to a TantivyIndexWrapper (returned by tantivy_index_open)
// - `error_out` is a valid, non-null pointer to a pointer where an error can be stored
//
// Undefined behavior if:
// - `index` is NULL or points to invalid memory
// - `error_out` is NULL
// - `index` has already been freed
//
// # Memory Ownership
// - Frees: *mut TantivyIndexWrapper (owned by caller)
// - Does NOT free: error_out (caller must free with tantivy_error_free)
//
// # Usage
// Call when done with the index to free all associated memory.
#[no_mangle]
pub unsafe extern "C" fn tantivy_index_close(
    index: *mut TantivyIndexWrapper,
    error_out: *mut *mut c_char,
) -> c_int {
    catch_ffi_panic(error_out, -1, || unsafe { tantivy_index_close_inner(index, error_out) })
}

unsafe fn tantivy_index_close_inner(
    index: *mut TantivyIndexWrapper,
    error_out: *mut *mut c_char,
) -> c_int {
    if error_out.is_null() {
        eprintln!("[TANTIVY_FFI] error_out is NULL in tantivy_index_close");
        return -1;
    }

    if index.is_null() {
        *error_out = create_error_string("Index is null");
        return -1;
    }

    let mut wrapper = Box::from_raw(index);

    // Never discard documents silently: commit pending changes before the
    // writer is released and report any failure to the caller.
    if wrapper.pending_changes {
        match wrapper.writer.commit() {
            Ok(_) => {}
            Err(e) => {
                *error_out = create_error_string(&format!(
                    "Failed to commit pending changes while closing: {}",
                    e
                ));
                return -1;
            }
        }
    }

    // Drop happens automatically
    0
}

// Add or update a document
//
// # Safety
// The caller must ensure:
// - `index` is a valid pointer to a TantivyIndexWrapper (returned by tantivy_index_open)
// - `doc_id` is a valid null-terminated C string
// - `fields` is a valid pointer to an array of DocField structs
// - `num_fields` is the number of fields in the array
// - `error_out` is a valid, non-null pointer to a pointer where an error can be stored
//
// Undefined behavior if:
// - `index`, `fields`, or `error_out` is NULL
// - `doc_id` is NULL or not null-terminated
// - `num_fields` doesn't match actual array length
#[no_mangle]
pub unsafe extern "C" fn tantivy_index_add_doc(
    index: *mut TantivyIndexWrapper,
    doc_id: *const c_char,
    fields: *const DocField,
    num_fields: size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    catch_ffi_panic(error_out, -1, || unsafe {
        tantivy_index_add_doc_inner(index, doc_id, fields, num_fields, error_out)
    })
}

unsafe fn tantivy_index_add_doc_inner(
    index: *mut TantivyIndexWrapper,
    doc_id: *const c_char,
    fields: *const DocField,
    num_fields: size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    if error_out.is_null() {
        eprintln!("[TANTIVY_FFI] error_out is NULL in tantivy_index_add_doc");
        return -1;
    }

    if index.is_null() {
        *error_out = create_error_string("Index is null");
        return -1;
    }

    let wrapper = &mut *index;

    // Validate field count to prevent resource exhaustion
    if num_fields > MAX_FIELDS_PER_DOCUMENT {
        *error_out = create_error_string(&format!(
            "Too many fields: {} exceeds maximum of {}",
            num_fields, MAX_FIELDS_PER_DOCUMENT
        ));
        return -1;
    }

    if num_fields > 0 && fields.is_null() {
        *error_out = create_error_string("fields array is null");
        return -1;
    }

    let doc_id_str = match c_str_to_string(doc_id) {
        Ok(id) => id,
        Err(_) => {
            *error_out = create_error_string("Invalid doc_id");
            return -1;
        }
    };

    if let Err(e) = validate_doc_id(&doc_id_str) {
        *error_out = create_error_string(&e);
        return -1;
    }

    let mut doc = tantivy::doc!();

    // Add document ID
    let id_field = match wrapper.schema.get_field("id") {
        Ok(field) => field,
        Err(e) => {
            *error_out = create_error_string(&format!("ID field not found: {}", e));
            return -1;
        }
    };

    doc.add_text(id_field, &doc_id_str);

    // Add fields
    let fields_slice = slice::from_raw_parts(fields, num_fields);
    for field in fields_slice {
        let key = match c_str_to_string(field.key) {
            Ok(k) => k,
            Err(_) => continue,
        };

        let value = match c_str_to_string(field.value) {
            Ok(v) => v,
            Err(_) => continue,
        };

        // Validate field value length to prevent memory exhaustion
        if value.len() > MAX_FIELD_VALUE_LENGTH {
            *error_out = create_error_string(&format!(
                "Field '{}' value too large: {} bytes exceeds maximum of {} bytes",
                key,
                value.len(),
                MAX_FIELD_VALUE_LENGTH
            ));
            return -1;
        }

        // Add field to document using shared helper
        match add_field_to_doc(&mut doc, &wrapper.schema, &key, &value, None) {
            Ok(()) => {}
            Err(e) => {
                *error_out = create_error_string(&e);
                return -1;
            }
        }
    }

    // Upsert: remove any previously indexed document with this ID so that
    // re-indexing an ID replaces it instead of appending a duplicate.
    wrapper.writer.delete_term(tantivy::Term::from_field_text(id_field, &doc_id_str));

    // Add document to writer
    match wrapper.writer.add_document(doc) {
        Ok(_) => {
            wrapper.pending_changes = true;
            0
        }
        Err(e) => {
            *error_out = create_error_string(&format!("Failed to add document: {}", e));
            -1
        }
    }
}

// Add multiple documents in a batch (more efficient than individual add_doc calls)
//
// Validation is all-or-nothing: every document is built and validated before any
// document is queued on the writer. If any document is invalid, nothing is
// added and the call returns -1. If the writer itself rejects a document after
// validation, the documents queued so far remain uncommitted and the error
// message reports how many were queued.
//
// # Safety
// The caller must ensure:
// - `index` is a valid pointer to a TantivyIndexWrapper (returned by tantivy_index_open)
// - `documents` is a valid pointer to an array of BatchDocument structs
// - `num_docs` is the number of documents in the array
// - `error_out` is a valid, non-null pointer to a pointer where an error can be stored
//
// Undefined behavior if:
// - `index`, `documents`, or `error_out` is NULL
// - `num_docs` doesn't match actual array length
// - Document or field pointers are invalid
#[no_mangle]
pub unsafe extern "C" fn tantivy_index_add_docs_batch(
    index: *mut TantivyIndexWrapper,
    documents: *const BatchDocument,
    num_docs: size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    catch_ffi_panic(error_out, -1, || unsafe {
        tantivy_index_add_docs_batch_inner(index, documents, num_docs, error_out)
    })
}

unsafe fn tantivy_index_add_docs_batch_inner(
    index: *mut TantivyIndexWrapper,
    documents: *const BatchDocument,
    num_docs: size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    if error_out.is_null() {
        eprintln!("[TANTIVY_FFI] error_out is NULL in tantivy_index_add_docs_batch");
        return -1;
    }

    if index.is_null() {
        *error_out = create_error_string("Index is null");
        return -1;
    }

    let wrapper = &mut *index;

    if num_docs == 0 {
        return 0;
    }

    // Reject oversized batches and null arrays before constructing slices.
    if num_docs > MAX_BATCH_DOCS {
        *error_out = create_error_string(&format!(
            "Too many documents: {} exceeds maximum of {}",
            num_docs, MAX_BATCH_DOCS
        ));
        return -1;
    }

    if documents.is_null() {
        *error_out = create_error_string("documents array is null");
        return -1;
    }

    let id_field = match wrapper.schema.get_field("id") {
        Ok(field) => field,
        Err(e) => {
            *error_out = create_error_string(&format!("ID field not found: {}", e));
            return -1;
        }
    };

    let docs_slice = slice::from_raw_parts(documents, num_docs);

    // Validate and build every document before touching the writer. This makes
    // a malformed batch all-or-nothing: no documents are queued when any
    // document fails validation, so retrying the batch cannot create duplicates.
    let mut prepared: Vec<(String, tantivy::TantivyDocument)> = Vec::with_capacity(num_docs);

    for (index, batch_doc) in docs_slice.iter().enumerate() {
        if batch_doc.num_fields > MAX_FIELDS_PER_DOCUMENT {
            *error_out = create_error_string(&format!(
                "Document {}: too many fields ({} exceeds maximum of {}); no documents were added",
                index, batch_doc.num_fields, MAX_FIELDS_PER_DOCUMENT
            ));
            return -1;
        }

        let doc_id_str = match c_str_to_string(batch_doc.doc_id) {
            Ok(id) => id,
            Err(_) => {
                *error_out = create_error_string(&format!(
                    "Document {}: invalid doc_id; no documents were added",
                    index
                ));
                return -1;
            }
        };

        if let Err(e) = validate_doc_id(&doc_id_str) {
            *error_out =
                create_error_string(&format!("Document {}: {}; no documents were added", index, e));
            return -1;
        }

        let mut doc = tantivy::doc!();

        // Add document ID
        doc.add_text(id_field, &doc_id_str);

        // Add fields
        if batch_doc.num_fields > 0 && batch_doc.fields.is_null() {
            *error_out = create_error_string(&format!(
                "Document {}: fields array is null; no documents were added",
                index
            ));
            return -1;
        }

        let fields_slice = slice::from_raw_parts(batch_doc.fields, batch_doc.num_fields);
        for field in fields_slice {
            let key = match c_str_to_string(field.key) {
                Ok(k) => k,
                Err(_) => continue,
            };

            let value = match c_str_to_string(field.value) {
                Ok(v) => v,
                Err(_) => continue,
            };

            // Validate field value length
            if value.len() > MAX_FIELD_VALUE_LENGTH {
                *error_out = create_error_string(&format!(
                    "Document {}: field '{}' value too large ({} bytes exceeds maximum of {} bytes); no documents were added",
                    index,
                    key,
                    value.len(),
                    MAX_FIELD_VALUE_LENGTH
                ));
                return -1;
            }

            // Add field to document using shared helper
            match add_field_to_doc(&mut doc, &wrapper.schema, &key, &value, Some(index)) {
                Ok(()) => {}
                Err(e) => {
                    *error_out = create_error_string(&format!("{}; no documents were added", e));
                    return -1;
                }
            }
        }

        prepared.push((doc_id_str, doc));
    }

    // Apply the prepared documents. Upsert semantics: remove any previously
    // indexed document with the same ID so re-indexing replaces it.
    for (index, (doc_id, doc)) in prepared.into_iter().enumerate() {
        wrapper.writer.delete_term(tantivy::Term::from_field_text(id_field, &doc_id));

        match wrapper.writer.add_document(doc) {
            Ok(_) => {
                wrapper.pending_changes = true;
            }
            Err(e) => {
                // Writer-level failures are not recoverable here: the already
                // queued documents cannot be rolled back without discarding
                // changes made before this batch. Report exactly how far the
                // batch got so the caller can retry only the remaining IDs.
                *error_out = create_error_string(&format!(
                    "Failed to add document {} of {}: {}; documents 0..{} were queued and remain uncommitted",
                    index,
                    num_docs,
                    e,
                    index
                ));
                return index as c_int;
            }
        }
    }

    num_docs as c_int
}

// Delete a document
//
// # Safety
// The caller must ensure:
// - `index` is a valid pointer to a TantivyIndexWrapper (returned by tantivy_index_open)
// - `doc_id` is a valid null-terminated C string
// - `error_out` is a valid, non-null pointer to a pointer where an error can be stored
//
// Undefined behavior if:
// - `index` or `error_out` is NULL
// - `doc_id` is NULL or not null-terminated
#[no_mangle]
pub unsafe extern "C" fn tantivy_index_delete_doc(
    index: *mut TantivyIndexWrapper,
    doc_id: *const c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    catch_ffi_panic(error_out, -1, || unsafe {
        tantivy_index_delete_doc_inner(index, doc_id, error_out)
    })
}

unsafe fn tantivy_index_delete_doc_inner(
    index: *mut TantivyIndexWrapper,
    doc_id: *const c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    if error_out.is_null() {
        eprintln!("[TANTIVY_FFI] error_out is NULL in tantivy_index_delete_doc");
        return -1;
    }

    if index.is_null() {
        *error_out = create_error_string("Index is null");
        return -1;
    }

    let wrapper = &mut *index;

    let doc_id_str = match c_str_to_string(doc_id) {
        Ok(id) => id,
        Err(_) => {
            *error_out = create_error_string("Invalid doc_id");
            return -1;
        }
    };

    if let Ok(id_field) = wrapper.schema.get_field("id") {
        let term = tantivy::Term::from_field_text(id_field, &doc_id_str);
        wrapper.writer.delete_term(term);
        wrapper.pending_changes = true;
        0
    } else {
        *error_out = create_error_string("ID field not found in schema");
        -1
    }
}

// Batch delete multiple documents
//
// # Memory Ownership
// - Borrows: *mut TantivyIndexWrapper (not freed by this function)
// - Borrows: doc_ids array and strings (not freed by this function)
// - Returns: count of deleted documents (c_int)
// - Allocates: error_out on error (owned by caller, must free with tantivy_error_free)
//
// # Note
// This function calls delete_term internally for each document ID.
// Tantivy doesn't provide a batch delete API, so this is implemented
// as a loop in Rust to reduce FFI round-trips compared to calling
// tantivy_index_delete_doc for each document.
#[no_mangle]
pub unsafe extern "C" fn tantivy_index_delete_docs(
    index: *mut TantivyIndexWrapper,
    doc_ids: *const *const c_char,
    num_ids: usize,
    error_out: *mut *mut c_char,
) -> c_int {
    catch_ffi_panic(error_out, -1, || unsafe {
        tantivy_index_delete_docs_inner(index, doc_ids, num_ids, error_out)
    })
}

unsafe fn tantivy_index_delete_docs_inner(
    index: *mut TantivyIndexWrapper,
    doc_ids: *const *const c_char,
    num_ids: usize,
    error_out: *mut *mut c_char,
) -> c_int {
    if error_out.is_null() {
        eprintln!("[TANTIVY_FFI] error_out is NULL in tantivy_index_delete_docs");
        return -1;
    }

    if index.is_null() {
        *error_out = create_error_string("Index is null");
        return -1;
    }

    let wrapper = &mut *index;

    if doc_ids.is_null() {
        *error_out = create_error_string("doc_ids array is null");
        return -1;
    }

    if num_ids > MAX_BATCH_DOCS {
        *error_out = create_error_string(&format!(
            "Too many document IDs: {} exceeds maximum of {}",
            num_ids, MAX_BATCH_DOCS
        ));
        return -1;
    }

    let id_field = match wrapper.schema.get_field("id") {
        Ok(field) => field,
        Err(_) => {
            *error_out = create_error_string("ID field not found in schema");
            return -1;
        }
    };

    let mut deleted_count: usize = 0;
    let mut error_count: usize = 0;

    // Delete each document ID
    for i in 0..num_ids {
        let doc_id_ptr = *doc_ids.add(i);

        if doc_id_ptr.is_null() {
            error_count += 1;
            continue;
        }

        let doc_id_str = match c_str_to_string(doc_id_ptr) {
            Ok(id) => id,
            Err(_) => {
                error_count += 1;
                continue;
            }
        };

        let term = tantivy::Term::from_field_text(id_field, &doc_id_str);
        wrapper.writer.delete_term(term);
        wrapper.pending_changes = true;
        deleted_count += 1;
    }

    if error_count > 0 {
        let msg = format!("Deleted {} documents with {} errors", deleted_count, error_count);
        *error_out = create_error_string(&msg);
    }

    deleted_count as c_int
}

// Search the index
//
// # Safety
// The caller must ensure:
// - `index` is a valid pointer to a TantivyIndexWrapper (returned by tantivy_index_open)
// - `query` is a valid null-terminated C string
// - `results_out` is a valid, non-null pointer to write result array pointer
// - `num_results_out` is a valid, non-null pointer to write result count
// - `error_out` is a valid, non-null pointer to a pointer where an error can be stored
//
// Undefined behavior if:
// - `index`, `results_out`, `num_results_out`, or `error_out` is NULL
// - `query` is NULL or not null-terminated
//
// # Memory Ownership
// - Returns: *mut TantivyResult array (owned by caller, must free with tantivy_result_free)
// - Borrows: *mut TantivyIndexWrapper (not freed by this function)
// - Borrows: query string (not freed by this function)
// - Allocates: error_out on error (owned by caller, must free with tantivy_error_free)
//
// # Result Array
// The returned TantivyResult array contains:
// - doc_id: *mut c_char (owned, will be freed by tantivy_result_free)
// - score: f32 (value type, no free needed)
// - highlight: *mut c_char (owned, will be freed by tantivy_result_free, currently NULL)
//
// # Usage
// 1. Call tantivy_index_search to populate results_out and num_results_out
// 2. Read results from the array (use num_results_out to iterate)
// 3. Call tantivy_result_free(results_out, num_results_out) to free memory
#[no_mangle]
pub unsafe extern "C" fn tantivy_index_search(
    index: *mut TantivyIndexWrapper,
    query: *const c_char,
    limit: size_t,
    offset: size_t,
    results_out: *mut *mut TantivyResult,
    num_results_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    catch_ffi_panic(error_out, -1, || unsafe {
        tantivy_index_search_inner(
            index,
            query,
            limit,
            offset,
            results_out,
            num_results_out,
            error_out,
        )
    })
}

unsafe fn tantivy_index_search_inner(
    index: *mut TantivyIndexWrapper,
    query: *const c_char,
    limit: size_t,
    offset: size_t,
    results_out: *mut *mut TantivyResult,
    num_results_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    if error_out.is_null() {
        eprintln!("[TANTIVY_FFI] error_out is NULL in tantivy_index_search");
        return -1;
    }

    if results_out.is_null() || num_results_out.is_null() {
        *error_out = create_error_string("results_out or num_results_out is null");
        return -1;
    }
    if index.is_null() {
        *error_out = create_error_string("Index is null");
        return -1;
    }

    let wrapper = &*index;

    // Validate search limit to prevent resource exhaustion
    if limit > MAX_SEARCH_LIMIT {
        *error_out = create_error_string(&format!(
            "Search limit too large: {} exceeds maximum of {}",
            limit, MAX_SEARCH_LIMIT
        ));
        return -1;
    }

    // A zero limit cannot return any documents; avoid parsing and searching.
    if limit == 0 {
        *results_out = std::ptr::null_mut();
        *num_results_out = 0;
        return 0;
    }

    let query_str = match c_str_to_string(query) {
        Ok(q) => q,
        Err(_) => {
            *error_out = create_error_string("Invalid query string");
            return -1;
        }
    };

    // Validate query length to prevent DoS attacks
    if query_str.len() > MAX_QUERY_LENGTH {
        *error_out = create_error_string(&format!(
            "Query too long: {} bytes exceeds maximum of {} bytes",
            query_str.len(),
            MAX_QUERY_LENGTH
        ));
        return -1;
    }

    // Get default search fields
    if wrapper.default_search_fields.is_empty() {
        *error_out = create_error_string("No default search fields available");
        return -1;
    }

    // Use cached QueryParser to avoid recreation on every search
    let parsed_query = match parse_query_or_error(&wrapper.query_parser, &query_str) {
        Ok(query) => query,
        Err(e) => {
            *error_out = create_error_string(&e);
            return -1;
        }
    };

    // Execute search
    // Collect enough documents to handle offset + limit for pagination
    // Use checked_add to prevent integer overflow (CWE-190)
    let searcher = wrapper.reader.searcher();
    let total = match offset.checked_add(limit) {
        Some(t) => t,
        None => {
            *error_out = create_error_string("Offset + limit overflow");
            return -1;
        }
    };

    // Validate total against MAX_SEARCH_LIMIT
    if total > MAX_SEARCH_LIMIT {
        *error_out = create_error_string(&format!(
            "Total results too large: {} exceeds maximum of {}",
            total, MAX_SEARCH_LIMIT
        ));
        return -1;
    }

    let top_docs =
        match searcher.search(&parsed_query, &TopDocs::with_limit(total).order_by_score()) {
            Ok(docs) => docs,
            Err(e) => {
                *error_out = create_error_string(&format!("Search failed: {}", e));
                return -1;
            }
        };

    // Resolve the ID field once instead of once per result.
    let id_field = wrapper.schema.get_field("id").ok();
    let mut id_columns = std::collections::HashMap::new();

    // Collect results, skipping offset and taking limit
    let mut results = Vec::new();
    for (score, doc_address) in top_docs.iter().skip(offset).take(limit) {
        let Some(id_field) = id_field else { continue };

        // Prefer the fast field; fall back to the stored document for indexes
        // created before the ID field was made a fast field.
        let doc_id = fast_field_first_str(&searcher, &mut id_columns, "id", *doc_address)
            .or_else(|| stored_field_first_str(&searcher, id_field, *doc_address));

        if let Some(doc_id) = doc_id {
            results.push(TantivyResult {
                doc_id: string_to_c_string(&doc_id),
                score: *score,
                highlight: std::ptr::null_mut(),
                doc_id_len: doc_id.len(),
                highlight_len: 0,
            });
        }
    }

    // Transfer ownership to C as a boxed slice
    // The caller MUST call tantivy_result_free() to avoid memory leaks
    let (results_ptr, results_len) = vec_into_raw_parts(results);

    *results_out = results_ptr;
    *num_results_out = results_len;

    0
}

// Normalize a term for a field: tokenized text fields store lowercase terms,
// while string fields are indexed with the raw tokenizer.
fn normalize_field_term(wrapper: &TantivyIndexWrapper, field: Field, value: &str) -> String {
    match wrapper.schema.get_field_entry(field).field_type() {
        FieldType::Str(options) => {
            let is_raw = options
                .get_indexing_options()
                .map(|indexing| indexing.tokenizer() == RAW_TOKENIZER_NAME)
                .unwrap_or(true);

            if is_raw {
                value.to_string()
            } else {
                value.to_lowercase()
            }
        }
        _ => value.to_string(),
    }
}

// Execute a pre-built query and write paginated results to the FFI outputs.
//
// # Safety
// `results_out`, `num_results_out`, and `error_out` must be valid pointers.
unsafe fn execute_query_search(
    wrapper: &TantivyIndexWrapper,
    query: &dyn tantivy::query::Query,
    limit: usize,
    offset: usize,
    results_out: *mut *mut TantivyResult,
    num_results_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    if results_out.is_null() || num_results_out.is_null() {
        *error_out = create_error_string("results_out or num_results_out is null");
        return -1;
    }

    if limit > MAX_SEARCH_LIMIT {
        *error_out = create_error_string(&format!(
            "Search limit too large: {} exceeds maximum of {}",
            limit, MAX_SEARCH_LIMIT
        ));
        return -1;
    }

    if limit == 0 {
        *results_out = std::ptr::null_mut();
        *num_results_out = 0;
        return 0;
    }

    let total = match offset.checked_add(limit) {
        Some(t) => t,
        None => {
            *error_out = create_error_string("Offset + limit overflow");
            return -1;
        }
    };

    if total > MAX_SEARCH_LIMIT {
        *error_out = create_error_string(&format!(
            "Total results too large: {} exceeds maximum of {}",
            total, MAX_SEARCH_LIMIT
        ));
        return -1;
    }

    let searcher = wrapper.reader.searcher();
    let top_docs = match searcher.search(query, &TopDocs::with_limit(total).order_by_score()) {
        Ok(docs) => docs,
        Err(e) => {
            *error_out = create_error_string(&format!("Search failed: {}", e));
            return -1;
        }
    };

    let id_field = wrapper.schema.get_field("id").ok();
    let mut id_columns = std::collections::HashMap::new();
    let mut results = Vec::new();

    for (score, doc_address) in top_docs.iter().skip(offset).take(limit) {
        let Some(id_field) = id_field else { continue };

        let doc_id = fast_field_first_str(&searcher, &mut id_columns, "id", *doc_address)
            .or_else(|| stored_field_first_str(&searcher, id_field, *doc_address));

        if let Some(doc_id) = doc_id {
            results.push(TantivyResult {
                doc_id: string_to_c_string(&doc_id),
                score: *score,
                highlight: std::ptr::null_mut(),
                doc_id_len: doc_id.len(),
                highlight_len: 0,
            });
        }
    }

    let (results_ptr, results_len) = vec_into_raw_parts(results);

    *results_out = results_ptr;
    *num_results_out = results_len;

    0
}

// Prefix search: matches documents whose field contains a term starting with
// `prefix`. Built directly as a PhrasePrefixQuery because the query parser has
// no wildcard support.
//
// # Safety
// The caller must ensure `index`, the string pointers, and the output pointers
// are valid for the duration of the call. See tantivy_index_search for details.
#[no_mangle]
pub unsafe extern "C" fn tantivy_index_search_prefix(
    index: *mut TantivyIndexWrapper,
    field: *const c_char,
    prefix: *const c_char,
    limit: size_t,
    offset: size_t,
    results_out: *mut *mut TantivyResult,
    num_results_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    catch_ffi_panic(error_out, -1, || unsafe {
        tantivy_index_search_prefix_inner(
            index,
            field,
            prefix,
            limit,
            offset,
            results_out,
            num_results_out,
            error_out,
        )
    })
}

#[allow(clippy::too_many_arguments)]
unsafe fn tantivy_index_search_prefix_inner(
    index: *mut TantivyIndexWrapper,
    field: *const c_char,
    prefix: *const c_char,
    limit: size_t,
    offset: size_t,
    results_out: *mut *mut TantivyResult,
    num_results_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    if error_out.is_null() {
        eprintln!("[TANTIVY_FFI] error_out is NULL in tantivy_index_search_prefix");
        return -1;
    }

    if index.is_null() {
        *error_out = create_error_string("Index is null");
        return -1;
    }

    let wrapper = &*index;

    let field_str = match c_str_to_string(field) {
        Ok(f) => f,
        Err(_) => {
            *error_out = create_error_string("Invalid field name");
            return -1;
        }
    };

    let field_entry = match wrapper.schema.get_field(&field_str) {
        Ok(f) => f,
        Err(e) => {
            *error_out = create_error_string(&format!("Field not found: {}", e));
            return -1;
        }
    };

    if !matches!(wrapper.schema.get_field_entry(field_entry).field_type(), FieldType::Str(_)) {
        *error_out = create_error_string("Prefix search requires a text or string field");
        return -1;
    }

    let prefix_str = match c_str_to_string(prefix) {
        Ok(p) => p,
        Err(_) => {
            *error_out = create_error_string("Invalid prefix string");
            return -1;
        }
    };

    if prefix_str.len() > MAX_QUERY_LENGTH {
        *error_out = create_error_string(&format!(
            "Prefix too long: {} bytes exceeds maximum of {} bytes",
            prefix_str.len(),
            MAX_QUERY_LENGTH
        ));
        return -1;
    }

    let normalized = normalize_field_term(wrapper, field_entry, &prefix_str);
    let mut prefix_query =
        PhrasePrefixQuery::new(vec![tantivy::Term::from_field_text(field_entry, &normalized)]);
    let max_expansions = (limit.min(MAX_SEARCH_LIMIT) as u32).saturating_mul(10).clamp(50, 10_000);
    prefix_query.set_max_expansions(max_expansions);

    execute_query_search(
        wrapper,
        &prefix_query,
        limit,
        offset,
        results_out,
        num_results_out,
        error_out,
    )
}

// Fuzzy search: matches documents containing a term within `distance` edits of
// `term`. Built directly as a FuzzyTermQuery because the query parser has no
// fuzzy term syntax.
//
// # Safety
// The caller must ensure `index`, the string pointers, and the output pointers
// are valid for the duration of the call. See tantivy_index_search for details.
#[no_mangle]
pub unsafe extern "C" fn tantivy_index_search_fuzzy(
    index: *mut TantivyIndexWrapper,
    field: *const c_char,
    term: *const c_char,
    distance: c_int,
    limit: size_t,
    offset: size_t,
    results_out: *mut *mut TantivyResult,
    num_results_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    catch_ffi_panic(error_out, -1, || unsafe {
        tantivy_index_search_fuzzy_inner(
            index,
            field,
            term,
            distance,
            limit,
            offset,
            results_out,
            num_results_out,
            error_out,
        )
    })
}

#[allow(clippy::too_many_arguments)]
unsafe fn tantivy_index_search_fuzzy_inner(
    index: *mut TantivyIndexWrapper,
    field: *const c_char,
    term: *const c_char,
    distance: c_int,
    limit: size_t,
    offset: size_t,
    results_out: *mut *mut TantivyResult,
    num_results_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    if error_out.is_null() {
        eprintln!("[TANTIVY_FFI] error_out is NULL in tantivy_index_search_fuzzy");
        return -1;
    }

    if index.is_null() {
        *error_out = create_error_string("Index is null");
        return -1;
    }

    let wrapper = &*index;

    // Fuzzy queries are expensive; reject large edit distances.
    if !(0..=2).contains(&distance) {
        *error_out = create_error_string(&format!(
            "Invalid distance: {} (must be between 0 and 2)",
            distance
        ));
        return -1;
    }

    let field_str = match c_str_to_string(field) {
        Ok(f) => f,
        Err(_) => {
            *error_out = create_error_string("Invalid field name");
            return -1;
        }
    };

    let field_entry = match wrapper.schema.get_field(&field_str) {
        Ok(f) => f,
        Err(e) => {
            *error_out = create_error_string(&format!("Field not found: {}", e));
            return -1;
        }
    };

    if !matches!(wrapper.schema.get_field_entry(field_entry).field_type(), FieldType::Str(_)) {
        *error_out = create_error_string("Fuzzy search requires a text or string field");
        return -1;
    }

    let term_str = match c_str_to_string(term) {
        Ok(t) => t,
        Err(_) => {
            *error_out = create_error_string("Invalid term string");
            return -1;
        }
    };

    if term_str.len() > MAX_QUERY_LENGTH {
        *error_out = create_error_string(&format!(
            "Term too long: {} bytes exceeds maximum of {} bytes",
            term_str.len(),
            MAX_QUERY_LENGTH
        ));
        return -1;
    }

    let normalized = normalize_field_term(wrapper, field_entry, &term_str);
    let fuzzy_term = tantivy::Term::from_field_text(field_entry, &normalized);
    let fuzzy_query = tantivy::query::FuzzyTermQuery::new(fuzzy_term, distance as u8, true);

    execute_query_search(
        wrapper,
        &fuzzy_query,
        limit,
        offset,
        results_out,
        num_results_out,
        error_out,
    )
}

// Count the documents matching a query
//
// Returns the exact number of matching documents, independent of any
// pagination window. This lets callers report a correct `total` for paginated
// results without fetching every match.
//
// # Safety
// The caller must ensure:
// - `index` is a valid pointer to a TantivyIndexWrapper (returned by tantivy_index_open)
// - `query` is a valid null-terminated C string
// - `count_out` is a valid, non-null pointer to write the match count
// - `error_out` is a valid, non-null pointer to a pointer where an error can be stored
//
// Undefined behavior if:
// - `index`, `count_out`, or `error_out` is NULL
// - `query` is NULL or not null-terminated
//
// # Memory Ownership
// - Borrows: *mut TantivyIndexWrapper (not freed by this function)
// - Borrows: query string (not freed by this function)
// - Allocates: error_out on error (owned by caller, must free with tantivy_error_free)
#[no_mangle]
pub unsafe extern "C" fn tantivy_index_count(
    index: *mut TantivyIndexWrapper,
    query: *const c_char,
    count_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    catch_ffi_panic(error_out, -1, || unsafe {
        tantivy_index_count_inner(index, query, count_out, error_out)
    })
}

unsafe fn tantivy_index_count_inner(
    index: *mut TantivyIndexWrapper,
    query: *const c_char,
    count_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    if error_out.is_null() {
        eprintln!("[TANTIVY_FFI] error_out is NULL in tantivy_index_count");
        return -1;
    }

    if count_out.is_null() {
        *error_out = create_error_string("count_out is null");
        return -1;
    }
    if index.is_null() {
        *error_out = create_error_string("Index is null");
        return -1;
    }

    let wrapper = &*index;

    let query_str = match c_str_to_string(query) {
        Ok(q) => q,
        Err(_) => {
            *error_out = create_error_string("Invalid query string");
            return -1;
        }
    };

    // Validate query length to prevent DoS attacks
    if query_str.len() > MAX_QUERY_LENGTH {
        *error_out = create_error_string(&format!(
            "Query too long: {} bytes exceeds maximum of {} bytes",
            query_str.len(),
            MAX_QUERY_LENGTH
        ));
        return -1;
    }

    // Get default search fields
    if wrapper.default_search_fields.is_empty() {
        *error_out = create_error_string("No default search fields available");
        return -1;
    }

    // Match search behavior: parse errors are reported instead of being
    // silently converted into an empty result set.
    let parsed_query = match parse_query_or_error(&wrapper.query_parser, &query_str) {
        Ok(query) => query,
        Err(e) => {
            *error_out = create_error_string(&e);
            return -1;
        }
    };

    let searcher = wrapper.reader.searcher();

    match searcher.search(&parsed_query, &Count) {
        Ok(count) => {
            *count_out = count;
            0
        }
        Err(e) => {
            *error_out = create_error_string(&format!("Count failed: {}", e));
            -1
        }
    }
}

// Get document by ID
// Returns a JSON string containing all document fields, or NULL if not found
//
// # Memory Ownership
// - Returns: *mut c_char JSON string (owned by caller, must free with tantivy_string_free)
// - Borrows: *mut TantivyIndexWrapper (not freed by this function)
// - Borrows: doc_id string (not freed by this function)
// - Writes: *json_len_out byte length of the returned JSON (0 when not found)
// - Allocates: error_out on error (owned by caller, must free with tantivy_error_free)
//
// # Return Value
// Returns JSON string with all document fields, or NULL if document not found.
// The caller is responsible for freeing the returned string using tantivy_string_free.
//
// # Example Output
// {"id":"doc-123","subject":"Test","body":"Content","from":"alice@example.com"}
#[no_mangle]
pub unsafe extern "C" fn tantivy_index_get_doc(
    index: *mut TantivyIndexWrapper,
    doc_id: *const c_char,
    json_len_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> *mut c_char {
    catch_ffi_panic(error_out, std::ptr::null_mut(), || unsafe {
        tantivy_index_get_doc_inner(index, doc_id, json_len_out, error_out)
    })
}

unsafe fn tantivy_index_get_doc_inner(
    index: *mut TantivyIndexWrapper,
    doc_id: *const c_char,
    json_len_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> *mut c_char {
    if error_out.is_null() {
        eprintln!("[TANTIVY_FFI] error_out is NULL in tantivy_index_get_doc");
        return std::ptr::null_mut();
    }

    if json_len_out.is_null() {
        *error_out = create_error_string("json_len_out is null");
        return std::ptr::null_mut();
    }

    *json_len_out = 0;

    if index.is_null() {
        *error_out = create_error_string("Index is null");
        return std::ptr::null_mut();
    }

    let wrapper = &*index;

    let id_str = match c_str_to_string(doc_id) {
        Ok(id) => id,
        Err(_) => {
            *error_out = create_error_string("Invalid doc_id string");
            return std::ptr::null_mut();
        }
    };

    // Use Term-based query to prevent query injection (CWE-943)
    // Term queries are safe from injection as they don't use QueryParser
    let id_field = match wrapper.schema.get_field("id") {
        Ok(field) => field,
        Err(e) => {
            *error_out = create_error_string(&format!("ID field not found: {}", e));
            return std::ptr::null_mut();
        }
    };

    let term_query = tantivy::query::TermQuery::new(
        tantivy::Term::from_field_text(id_field, &id_str),
        IndexRecordOption::Basic,
    );

    let searcher = wrapper.reader.searcher();
    let top_docs = match searcher.search(&term_query, &TopDocs::with_limit(1).order_by_score()) {
        Ok(docs) => docs,
        Err(e) => {
            *error_out = create_error_string(&format!("Get doc failed: {}", e));
            return std::ptr::null_mut();
        }
    };

    // Get the first (and only) result
    for (_score, doc_address) in top_docs.iter() {
        if let Ok(retrieved_doc) = searcher.doc::<tantivy::TantivyDocument>(*doc_address) {
            // Convert document to JSON map
            let json_map = document_to_json_map(&retrieved_doc, &wrapper.schema);

            // Convert to JSON string
            let json_str = match serde_json::to_string(&json_map) {
                Ok(j) => j,
                Err(e) => {
                    *error_out = create_error_string(&format!("JSON serialization failed: {}", e));
                    return std::ptr::null_mut();
                }
            };

            let ptr = string_to_c_string(&json_str);

            if !ptr.is_null() {
                *json_len_out = json_str.len();
            }

            return ptr;
        }
    }

    // Document not found
    std::ptr::null_mut()
}

// Commit pending changes
//
// # Safety
// The caller must ensure:
// - `index` is a valid pointer to a TantivyIndexWrapper (returned by tantivy_index_open)
// - `error_out` is a valid, non-null pointer to a pointer where an error can be stored
//
// Undefined behavior if:
// - `index` or `error_out` is NULL
//
// # Memory Ownership
// - Borrows: *mut TantivyIndexWrapper (not freed by this function)
// - Allocates: error_out on error (owned by caller, must free with tantivy_error_free)
#[no_mangle]
pub unsafe extern "C" fn tantivy_index_commit(
    index: *mut TantivyIndexWrapper,
    error_out: *mut *mut c_char,
) -> c_int {
    catch_ffi_panic(error_out, -1, || unsafe { tantivy_index_commit_inner(index, error_out) })
}

unsafe fn tantivy_index_commit_inner(
    index: *mut TantivyIndexWrapper,
    error_out: *mut *mut c_char,
) -> c_int {
    if error_out.is_null() {
        eprintln!("[TANTIVY_FFI] error_out is NULL in tantivy_index_commit");
        return -1;
    }

    if index.is_null() {
        *error_out = create_error_string("Index is null");
        return -1;
    }

    let wrapper = &mut *index;

    match wrapper.writer.commit() {
        Ok(_) => {
            wrapper.pending_changes = false;
            // Trigger reader reload
            let _ = wrapper.reader.reload();
            0
        }
        Err(e) => {
            *error_out = create_error_string(&format!("Commit failed: {}", e));
            -1
        }
    }
}

// Rollback pending changes
//
// # Safety
// The caller must ensure:
// - `index` is a valid pointer to a TantivyIndexWrapper (returned by tantivy_index_open)
// - `error_out` is a valid, non-null pointer to a pointer where an error can be stored
//
// Undefined behavior if:
// - `index` or `error_out` is NULL
//
// # Memory Ownership
// - Borrows: *mut TantivyIndexWrapper (not freed by this function)
// - Allocates: error_out on error (owned by caller, must free with tantivy_error_free)
#[no_mangle]
pub unsafe extern "C" fn tantivy_index_rollback(
    index: *mut TantivyIndexWrapper,
    error_out: *mut *mut c_char,
) -> c_int {
    catch_ffi_panic(error_out, -1, || unsafe { tantivy_index_rollback_inner(index, error_out) })
}

unsafe fn tantivy_index_rollback_inner(
    index: *mut TantivyIndexWrapper,
    error_out: *mut *mut c_char,
) -> c_int {
    if error_out.is_null() {
        eprintln!("[TANTIVY_FFI] error_out is NULL in tantivy_index_rollback");
        return -1;
    }

    if index.is_null() {
        *error_out = create_error_string("Index is null");
        return -1;
    }

    let wrapper = &mut *index;

    match wrapper.writer.rollback() {
        Ok(_) => {
            wrapper.pending_changes = false;
            0
        }
        Err(e) => {
            *error_out = create_error_string(&format!("Rollback failed: {}", e));
            -1
        }
    }
}

// Free search results
//
// # Safety
// The caller must ensure:
// - `results` is a valid pointer to a TantivyResult array (returned by tantivy_index_search)
// - `num_results` matches the number of results in the array
//
// Undefined behavior if:
// - `results` is NULL (function handles this gracefully)
// - `num_results` doesn't match actual array length
// - Results or strings within have already been freed
//
// # Memory Ownership
// - Frees: TantivyResult array and all contained strings (doc_id, highlight)
//
// # Usage
// Call this after processing search results to free all allocated memory.
#[no_mangle]
pub unsafe extern "C" fn tantivy_result_free(results: *mut TantivyResult, num_results: size_t) {
    catch_ffi_panic(std::ptr::null_mut(), (), || unsafe {
        tantivy_result_free_inner(results, num_results)
    })
}

unsafe fn tantivy_result_free_inner(results: *mut TantivyResult, num_results: size_t) {
    if results.is_null() || num_results == 0 {
        return;
    }

    let results_slice = slice::from_raw_parts_mut(results, num_results);
    for result in results_slice.iter_mut() {
        if !result.doc_id.is_null() {
            let _ = CString::from_raw(result.doc_id);
        }
        if !result.highlight.is_null() {
            let _ = CString::from_raw(result.highlight);
        }
    }
    free_boxed_slice(results, num_results);
}

// Free error string
//
// # Safety
// The caller must ensure:
// - `error` is a valid pointer to a null-terminated C string (returned by FFI functions)
//
// Undefined behavior if:
// - `error` is NULL (function handles this gracefully)
// - `error` has already been freed
// - `error` was not allocated by this library's FFI functions
//
// # Memory Ownership
// - Frees: error string (owned by caller, allocated by FFI functions)
#[no_mangle]
pub unsafe extern "C" fn tantivy_error_free(error: *mut c_char) {
    catch_ffi_panic(std::ptr::null_mut(), (), || unsafe { tantivy_error_free_inner(error) })
}

unsafe fn tantivy_error_free_inner(error: *mut c_char) {
    if !error.is_null() {
        let _ = CString::from_raw(error);
    }
}

// Free string returned by tantivy_index_get_doc
//
// # Safety
// The caller must ensure:
// - `s` is a valid pointer to a null-terminated C string (returned by tantivy_index_get_doc)
//
// Undefined behavior if:
// - `s` is NULL (function handles this gracefully)
// - `s` has already been freed
// - `s` was not allocated by this library's FFI functions
//
// # Memory Ownership
// - Frees: string (owned by caller, allocated by tantivy_index_get_doc)
#[no_mangle]
pub unsafe extern "C" fn tantivy_string_free(s: *mut c_char) {
    catch_ffi_panic(std::ptr::null_mut(), (), || unsafe { tantivy_string_free_inner(s) })
}

unsafe fn tantivy_string_free_inner(s: *mut c_char) {
    if !s.is_null() {
        let _ = CString::from_raw(s);
    }
}

// Get multiple documents by their IDs
// Missing documents are represented as empty strings in the array
//
// `doc_lengths_out` must point to storage for `num_ids` `size_t` values; the
// byte length of each returned JSON string is written there (0 for a missing
// document).
#[no_mangle]
pub unsafe extern "C" fn tantivy_index_get_docs(
    index: *mut TantivyIndexWrapper,
    doc_ids: *const *const c_char,
    num_ids: size_t,
    doc_lengths_out: *mut size_t,
    num_results_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> *mut *mut c_char {
    catch_ffi_panic(error_out, std::ptr::null_mut(), || unsafe {
        tantivy_index_get_docs_inner(
            index,
            doc_ids,
            num_ids,
            doc_lengths_out,
            num_results_out,
            error_out,
        )
    })
}

unsafe fn tantivy_index_get_docs_inner(
    index: *mut TantivyIndexWrapper,
    doc_ids: *const *const c_char,
    num_ids: size_t,
    doc_lengths_out: *mut size_t,
    num_results_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> *mut *mut c_char {
    if error_out.is_null() {
        eprintln!("[TANTIVY_FFI] error_out is NULL in tantivy_index_get_docs");
        return std::ptr::null_mut();
    }

    if num_results_out.is_null() {
        *error_out = create_error_string("num_results_out is null");
        return std::ptr::null_mut();
    }

    if doc_lengths_out.is_null() {
        *error_out = create_error_string("doc_lengths_out is null");
        return std::ptr::null_mut();
    }

    if index.is_null() {
        *error_out = create_error_string("Index is null");
        return std::ptr::null_mut();
    }

    let wrapper = &*index;

    if num_ids == 0 {
        *num_results_out = 0;
        return std::ptr::null_mut();
    }

    if doc_ids.is_null() {
        *error_out = create_error_string("doc_ids array is null");
        return std::ptr::null_mut();
    }

    if num_ids > MAX_BATCH_DOCS {
        *error_out = create_error_string(&format!(
            "Too many document IDs: {} exceeds maximum of {}",
            num_ids, MAX_BATCH_DOCS
        ));
        return std::ptr::null_mut();
    }

    let ids_slice = slice::from_raw_parts(doc_ids, num_ids);

    let id_field = match wrapper.schema.get_field("id") {
        Ok(field) => field,
        Err(e) => {
            *error_out = create_error_string(&format!("ID field not found: {}", e));
            return std::ptr::null_mut();
        }
    };

    // Collect valid IDs and build a single term-set query. Invalid IDs are
    // represented as None so the output preserves the caller's ordering.
    let mut parsed_ids: Vec<Option<String>> = Vec::with_capacity(num_ids);
    let mut terms = Vec::with_capacity(num_ids);

    for &id_ptr in ids_slice {
        match c_str_to_string(id_ptr) {
            Ok(id) if !id.is_empty() && id.len() <= MAX_DOC_ID_LENGTH => {
                terms.push(tantivy::Term::from_field_text(id_field, &id));
                parsed_ids.push(Some(id));
            }
            _ => parsed_ids.push(None),
        }
    }

    let searcher = wrapper.reader.searcher();
    let mut documents: std::collections::HashMap<String, String> =
        std::collections::HashMap::with_capacity(terms.len());

    if !terms.is_empty() {
        // One search for the whole batch instead of one search per ID.
        let query = BooleanQuery::new_multiterms_query(terms);

        match searcher.search(&query, &DocSetCollector) {
            Ok(addresses) => {
                for address in addresses {
                    let Ok(retrieved_doc) = searcher.doc::<tantivy::TantivyDocument>(address)
                    else {
                        continue;
                    };

                    let Some(id_value) = retrieved_doc.get_first(id_field) else {
                        continue;
                    };

                    let Some(id_str) = id_value.as_str() else {
                        continue;
                    };

                    // Convert document to JSON map (without score)
                    let json_map = document_to_json_map(&retrieved_doc, &wrapper.schema);

                    if let Ok(json) = serde_json::to_string(&json_map) {
                        documents.insert(id_str.to_string(), json);
                    }
                }
            }
            Err(e) => {
                *error_out = create_error_string(&format!("Batch get failed: {}", e));
                return std::ptr::null_mut();
            }
        }
    }

    // Produce one C string per requested ID so duplicate IDs do not share
    // ownership and can be freed independently. The matching byte length is
    // written to `doc_lengths_out`, which the caller allocated with room for
    // `num_ids` entries.
    let lengths = slice::from_raw_parts_mut(doc_lengths_out, num_ids);
    let mut results: Vec<*mut c_char> = Vec::with_capacity(num_ids);

    for (index, id) in parsed_ids.into_iter().enumerate() {
        let json = id.and_then(|id| documents.get(&id));

        let (ptr, len) = match json {
            Some(json) => {
                let ptr = string_to_c_string(json);
                let len = if ptr.is_null() { 0 } else { json.len() };
                (ptr, len)
            }
            None => (std::ptr::null_mut(), 0),
        };

        lengths[index] = len;
        results.push(ptr);
    }

    // Transfer ownership to C as a boxed slice
    // The caller MUST call tantivy_docs_array_free() to avoid memory leaks
    let (results_ptr, results_len) = vec_into_raw_parts(results);

    *num_results_out = results_len;
    results_ptr
}

// Free multiple documents array
#[no_mangle]
pub unsafe extern "C" fn tantivy_docs_array_free(docs: *mut *mut c_char, num_docs: size_t) {
    catch_ffi_panic(std::ptr::null_mut(), (), || unsafe {
        tantivy_docs_array_free_inner(docs, num_docs)
    })
}

unsafe fn tantivy_docs_array_free_inner(docs: *mut *mut c_char, num_docs: size_t) {
    if docs.is_null() || num_docs == 0 {
        return;
    }

    let docs_slice = slice::from_raw_parts_mut(docs, num_docs);
    for doc_ptr in docs_slice.iter_mut() {
        if !doc_ptr.is_null() {
            let _ = CString::from_raw(*doc_ptr);
        }
    }
    free_boxed_slice(docs, num_docs);
}

// Perform a terms aggregation (count documents by field values)
// Returns an array of aggregation results sorted by count (descending)
#[no_mangle]
pub unsafe extern "C" fn tantivy_aggregate_terms(
    index: *mut TantivyIndexWrapper,
    field_name: *const c_char,
    query: *const c_char,
    limit: size_t,
    results_out: *mut *mut TantivyAggregationResult,
    num_results_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    catch_ffi_panic(error_out, -1, || unsafe {
        tantivy_aggregate_terms_inner(
            index,
            field_name,
            query,
            limit,
            results_out,
            num_results_out,
            error_out,
        )
    })
}

unsafe fn tantivy_aggregate_terms_inner(
    index: *mut TantivyIndexWrapper,
    field_name: *const c_char,
    query: *const c_char,
    limit: size_t,
    results_out: *mut *mut TantivyAggregationResult,
    num_results_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    if error_out.is_null() {
        eprintln!("[TANTIVY_FFI] error_out is NULL in tantivy_aggregate_terms");
        return -1;
    }

    if results_out.is_null() || num_results_out.is_null() {
        *error_out = create_error_string("results_out or num_results_out is null");
        return -1;
    }

    if index.is_null() {
        *error_out = create_error_string("Index is null");
        return -1;
    }

    let wrapper = &*index;

    // Validate aggregation limit to prevent resource exhaustion
    if limit > MAX_SEARCH_LIMIT {
        *error_out = create_error_string(&format!(
            "Aggregation limit too large: {} exceeds maximum of {}",
            limit, MAX_SEARCH_LIMIT
        ));
        return -1;
    }

    let field_str = match c_str_to_string(field_name) {
        Ok(f) => f,
        Err(_) => {
            *error_out = create_error_string("Invalid field name");
            return -1;
        }
    };

    let field = match wrapper.schema.get_field(&field_str) {
        Ok(f) => f,
        Err(e) => {
            *error_out = create_error_string(&format!("Field not found: {}", e));
            return -1;
        }
    };

    let query_str = match c_str_to_string(query) {
        Ok(q) => q,
        Err(_) => {
            *error_out = create_error_string("Invalid query string");
            return -1;
        }
    };

    // Validate query length to prevent DoS attacks
    if query_str.len() > MAX_QUERY_LENGTH {
        *error_out = create_error_string(&format!(
            "Query too long: {} bytes exceeds maximum of {} bytes",
            query_str.len(),
            MAX_QUERY_LENGTH
        ));
        return -1;
    }

    // Get default search fields
    if wrapper.default_search_fields.is_empty() {
        *error_out = create_error_string("No default search fields available");
        return -1;
    }

    // Use cached QueryParser to avoid recreation on every aggregation
    let parsed_query = match parse_query_or_error(&wrapper.query_parser, &query_str) {
        Ok(query) => query,
        Err(e) => {
            *error_out = create_error_string(&e);
            return -1;
        }
    };

    let searcher = wrapper.reader.searcher();

    // A limit of 0 keeps the historical "all buckets up to the maximum" behaviour.
    let bucket_limit = if limit == 0 { MAX_SEARCH_LIMIT } else { limit };

    // Use Tantivy's fast-field terms aggregation when available; otherwise scan
    // all matching documents so counts are not limited to the top-N scored docs.
    let entry = wrapper.schema.get_field_entry(field);
    let use_fast = entry.is_fast()
        && matches!(
            entry.field_type(),
            FieldType::Str(_)
                | FieldType::U64(_)
                | FieldType::I64(_)
                | FieldType::F64(_)
                | FieldType::Bool(_)
        );

    let mut_results = if use_fast {
        match aggregate_terms_fast(&searcher, parsed_query.as_ref(), &field_str, bucket_limit) {
            Ok(results) => results,
            Err(e) => {
                *error_out = create_error_string(&format!("Aggregation failed: {}", e));
                return -1;
            }
        }
    } else {
        match aggregate_terms_scan(&searcher, parsed_query.as_ref(), field, bucket_limit) {
            Ok(results) => results,
            Err(e) => {
                *error_out = create_error_string(&format!("Aggregation failed: {}", e));
                return -1;
            }
        }
    };

    let results: Vec<TantivyAggregationResult> = mut_results
        .into_iter()
        .map(|(key, count)| TantivyAggregationResult {
            key: string_to_c_string(&key),
            count,
            key_len: key.len(),
        })
        .collect();

    // Transfer ownership to C as a boxed slice
    // The caller MUST call tantivy_aggregation_results_free() to avoid memory leaks
    let (results_ptr, results_len) = vec_into_raw_parts(results);

    *results_out = results_ptr;
    *num_results_out = results_len;

    0
}

// Free aggregation results
#[no_mangle]
pub unsafe extern "C" fn tantivy_aggregation_results_free(
    results: *mut TantivyAggregationResult,
    num_results: size_t,
) {
    catch_ffi_panic(std::ptr::null_mut(), (), || unsafe {
        tantivy_aggregation_results_free_inner(results, num_results)
    })
}

unsafe fn tantivy_aggregation_results_free_inner(
    results: *mut TantivyAggregationResult,
    num_results: size_t,
) {
    if results.is_null() || num_results == 0 {
        return;
    }

    let results_slice = slice::from_raw_parts_mut(results, num_results);
    for result in results_slice.iter_mut() {
        if !result.key.is_null() {
            let _ = CString::from_raw(result.key);
        }
    }
    free_boxed_slice(results, num_results);
}

// Helper function to convert suggestions HashMap to sorted TantivySuggestion array
fn convert_suggestions_to_results(
    suggestions: std::collections::HashMap<String, f32>,
) -> Vec<TantivySuggestion> {
    let mut sorted_suggestions: Vec<(String, f32)> = suggestions.into_iter().collect();
    sorted_suggestions.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    sorted_suggestions
        .into_iter()
        .map(|(text, score)| TantivySuggestion {
            text: string_to_c_string(&text),
            score,
            text_len: text.len(),
        })
        .collect()
}

// Autocomplete: Get suggestions for a prefix query
#[no_mangle]
pub unsafe extern "C" fn tantivy_autocomplete(
    index: *mut TantivyIndexWrapper,
    field: *const c_char,
    prefix: *const c_char,
    limit: size_t,
    results_out: *mut *mut TantivySuggestion,
    num_results_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    catch_ffi_panic(error_out, -1, || unsafe {
        tantivy_autocomplete_inner(
            index,
            field,
            prefix,
            limit,
            results_out,
            num_results_out,
            error_out,
        )
    })
}

unsafe fn tantivy_autocomplete_inner(
    index: *mut TantivyIndexWrapper,
    field: *const c_char,
    prefix: *const c_char,
    limit: size_t,
    results_out: *mut *mut TantivySuggestion,
    num_results_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    if error_out.is_null() {
        eprintln!("[TANTIVY_FFI] error_out is NULL in tantivy_autocomplete");
        return -1;
    }

    if results_out.is_null() || num_results_out.is_null() {
        *error_out = create_error_string("results_out or num_results_out is null");
        return -1;
    }

    if index.is_null() {
        *error_out = create_error_string("Index is null");
        return -1;
    }

    let wrapper = &*index;

    // Validate autocomplete limit to prevent resource exhaustion
    if limit > MAX_SEARCH_LIMIT {
        *error_out = create_error_string(&format!(
            "Autocomplete limit too large: {} exceeds maximum of {}",
            limit, MAX_SEARCH_LIMIT
        ));
        return -1;
    }

    let field_str = match c_str_to_string(field) {
        Ok(f) => f,
        Err(_) => {
            *error_out = create_error_string("Invalid field name");
            return -1;
        }
    };

    let field_entry = match wrapper.schema.get_field(&field_str) {
        Ok(f) => f,
        Err(e) => {
            *error_out = create_error_string(&format!("Field not found: {}", e));
            return -1;
        }
    };

    let prefix_str = match c_str_to_string(prefix) {
        Ok(p) => p,
        Err(_) => {
            *error_out = create_error_string("Invalid prefix string");
            return -1;
        }
    };

    // Validate prefix length to prevent DoS attacks
    if prefix_str.len() > MAX_QUERY_LENGTH {
        *error_out = create_error_string(&format!(
            "Prefix too long: {} bytes exceeds maximum of {} bytes",
            prefix_str.len(),
            MAX_QUERY_LENGTH
        ));
        return -1;
    }

    // Build a prefix query directly instead of routing a wildcard through the
    // QueryParser. PhrasePrefixQuery handles tokenized fields correctly and
    // avoids the parsing issues that wildcard queries have on text fields.
    let normalized_prefix = match wrapper.schema.get_field_entry(field_entry).field_type() {
        FieldType::Str(options) => {
            let is_raw = options
                .get_indexing_options()
                .map(|indexing| indexing.tokenizer() == RAW_TOKENIZER_NAME)
                .unwrap_or(true);

            if is_raw {
                prefix_str.clone()
            } else {
                prefix_str.to_lowercase()
            }
        }
        _ => {
            *error_out = create_error_string("Autocomplete requires a text or string field");
            return -1;
        }
    };

    let mut prefix_query = PhrasePrefixQuery::new(vec![tantivy::Term::from_field_text(
        field_entry,
        &normalized_prefix,
    )]);
    prefix_query.set_max_expansions((limit as u32).saturating_mul(10).clamp(50, 10_000));

    let searcher = wrapper.reader.searcher();
    let top_docs =
        match searcher.search(&prefix_query, &TopDocs::with_limit(limit).order_by_score()) {
            Ok(docs) => docs,
            Err(e) => {
                *error_out = create_error_string(&format!("Autocomplete search failed: {}", e));
                return -1;
            }
        };

    let mut suggestions: std::collections::HashMap<String, f32> =
        std::collections::HashMap::with_capacity(limit);
    let mut field_columns = std::collections::HashMap::new();

    for (score, doc_address) in top_docs.iter() {
        // Read the field from the fast field instead of decompressing the
        // stored document (with a fallback for older indexes).
        let suggestion =
            fast_field_first_str(&searcher, &mut field_columns, &field_str, *doc_address)
                .or_else(|| stored_field_first_str(&searcher, field_entry, *doc_address));

        if let Some(suggestion) = suggestion {
            let current_score = *suggestions.get(&suggestion).unwrap_or(&0.0);
            if *score > current_score {
                suggestions.insert(suggestion, *score);
            }
        }
    }

    let results = convert_suggestions_to_results(suggestions);

    // Transfer ownership to C as a boxed slice
    // The caller MUST call tantivy_suggestions_free() to avoid memory leaks
    let (results_ptr, results_len) = vec_into_raw_parts(results);

    *results_out = results_ptr;
    *num_results_out = results_len;

    0
}

// Did-you-mean: Get similar terms using fuzzy query
#[no_mangle]
pub unsafe extern "C" fn tantivy_did_you_mean(
    index: *mut TantivyIndexWrapper,
    field: *const c_char,
    term: *const c_char,
    distance: c_int,
    limit: size_t,
    results_out: *mut *mut TantivySuggestion,
    num_results_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    catch_ffi_panic(error_out, -1, || unsafe {
        tantivy_did_you_mean_inner(
            index,
            field,
            term,
            distance,
            limit,
            results_out,
            num_results_out,
            error_out,
        )
    })
}

#[allow(clippy::too_many_arguments)]
unsafe fn tantivy_did_you_mean_inner(
    index: *mut TantivyIndexWrapper,
    field: *const c_char,
    term: *const c_char,
    distance: c_int,
    limit: size_t,
    results_out: *mut *mut TantivySuggestion,
    num_results_out: *mut size_t,
    error_out: *mut *mut c_char,
) -> c_int {
    if error_out.is_null() {
        eprintln!("[TANTIVY_FFI] error_out is NULL in tantivy_did_you_mean");
        return -1;
    }

    if results_out.is_null() || num_results_out.is_null() {
        *error_out = create_error_string("results_out or num_results_out is null");
        return -1;
    }

    if index.is_null() {
        *error_out = create_error_string("Index is null");
        return -1;
    }

    let wrapper = &*index;

    // Validate fuzzy search limit to prevent resource exhaustion
    if limit > MAX_SEARCH_LIMIT {
        *error_out = create_error_string(&format!(
            "Fuzzy search limit too large: {} exceeds maximum of {}",
            limit, MAX_SEARCH_LIMIT
        ));
        return -1;
    }

    // Fuzzy queries are expensive; reject large edit distances.
    if !(0..=2).contains(&distance) {
        *error_out = create_error_string(&format!(
            "Invalid distance: {} (must be between 0 and 2)",
            distance
        ));
        return -1;
    }

    let distance = distance as u8;

    let field_str = match c_str_to_string(field) {
        Ok(f) => f,
        Err(_) => {
            *error_out = create_error_string("Invalid field name");
            return -1;
        }
    };

    let field_entry = match wrapper.schema.get_field(&field_str) {
        Ok(f) => f,
        Err(e) => {
            *error_out = create_error_string(&format!("Field not found: {}", e));
            return -1;
        }
    };

    let term_str = match c_str_to_string(term) {
        Ok(t) => t,
        Err(_) => {
            *error_out = create_error_string("Invalid term string");
            return -1;
        }
    };

    // Validate term length to prevent DoS attacks
    if term_str.len() > MAX_QUERY_LENGTH {
        *error_out = create_error_string(&format!(
            "Term too long: {} bytes exceeds maximum of {} bytes",
            term_str.len(),
            MAX_QUERY_LENGTH
        ));
        return -1;
    }

    let fuzzy_term = tantivy::Term::from_field_text(field_entry, &term_str);
    let fuzzy_query = tantivy::query::FuzzyTermQuery::new(fuzzy_term, distance, true);

    let searcher = wrapper.reader.searcher();
    let top_docs = match searcher.search(&fuzzy_query, &TopDocs::with_limit(limit).order_by_score())
    {
        Ok(docs) => docs,
        Err(e) => {
            *error_out = create_error_string(&format!("Fuzzy search failed: {}", e));
            return -1;
        }
    };

    let mut suggestions: std::collections::HashMap<String, f32> =
        std::collections::HashMap::with_capacity(limit);
    let mut field_columns = std::collections::HashMap::new();

    for (score, doc_address) in top_docs.iter() {
        // Read the field from the fast field instead of decompressing the
        // stored document (with a fallback for older indexes).
        let suggestion =
            fast_field_first_str(&searcher, &mut field_columns, &field_str, *doc_address)
                .or_else(|| stored_field_first_str(&searcher, field_entry, *doc_address));

        if let Some(suggestion) = suggestion {
            let current_score = *suggestions.get(&suggestion).unwrap_or(&0.0);
            if *score > current_score {
                suggestions.insert(suggestion, *score);
            }
        }
    }

    let results = convert_suggestions_to_results(suggestions);

    // Transfer ownership to C as a boxed slice
    // The caller MUST call tantivy_suggestions_free() to avoid memory leaks
    let (results_ptr, results_len) = vec_into_raw_parts(results);

    *results_out = results_ptr;
    *num_results_out = results_len;

    0
}

// Free suggestions results
#[no_mangle]
pub unsafe extern "C" fn tantivy_suggestions_free(
    results: *mut TantivySuggestion,
    num_results: size_t,
) {
    catch_ffi_panic(std::ptr::null_mut(), (), || unsafe {
        tantivy_suggestions_free_inner(results, num_results)
    })
}

unsafe fn tantivy_suggestions_free_inner(results: *mut TantivySuggestion, num_results: size_t) {
    if results.is_null() || num_results == 0 {
        return;
    }

    let results_slice = slice::from_raw_parts_mut(results, num_results);
    for result in results_slice.iter_mut() {
        if !result.text.is_null() {
            let _ = CString::from_raw(result.text);
        }
    }
    free_boxed_slice(results, num_results);
}

// Simple ping function to check if the FFI library is loaded
// Returns 1 if the library is available, 0 otherwise
// This is much more efficient than creating an index just to check availability
#[no_mangle]
pub unsafe extern "C" fn tantivy_ping() -> isize {
    catch_ffi_panic(std::ptr::null_mut(), -1, || unsafe { tantivy_ping_inner() })
}

unsafe fn tantivy_ping_inner() -> isize {
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{self, offset_of};

    // Test-only FFI entry point that panics on purpose. It goes through the
    // same `catch_ffi_panic` wrapper as every exported function.
    #[no_mangle]
    pub unsafe extern "C" fn tantivy_test_panic_through_guard(
        error_out: *mut *mut c_char,
    ) -> c_int {
        catch_ffi_panic(error_out, -1, || panic!("intentional test panic"))
    }

    #[test]
    fn test_exported_function_converts_panic_to_error() {
        let mut error: *mut c_char = std::ptr::null_mut();
        let error_out: *mut *mut c_char = &mut error;

        let result = unsafe { tantivy_test_panic_through_guard(error_out) };

        assert_eq!(result, -1);
        assert!(!error.is_null(), "panic should set error_out");

        let message = unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned();
        assert!(message.contains("intentional test panic"), "unexpected panic message: {message}");

        unsafe {
            let _ = CString::from_raw(error);
        }
    }

    #[test]
    fn test_panic_guard_tolerates_null_error_out() {
        let result = unsafe { tantivy_test_panic_through_guard(std::ptr::null_mut()) };

        assert_eq!(result, -1);
    }

    #[test]
    fn print_ffi_struct_layouts() {
        println!("=== FFI Struct Layouts ===");
        println!();

        println!("TantivyConfig:");
        println!("  size: {}", mem::size_of::<TantivyConfig>());
        println!("  offset(index_path): {}", offset_of!(TantivyConfig, index_path));
        println!(
            "  offset(reader_memory_budget_bytes): {}",
            offset_of!(TantivyConfig, reader_memory_budget_bytes)
        );
        println!(
            "  offset(writer_memory_budget_bytes): {}",
            offset_of!(TantivyConfig, writer_memory_budget_bytes)
        );
        println!("  offset(num_threads): {}", offset_of!(TantivyConfig, num_threads));
        println!("  offset(schema_json): {}", offset_of!(TantivyConfig, schema_json));
        println!();

        println!("TantivyResult:");
        println!("  size: {}", mem::size_of::<TantivyResult>());
        println!("  offset(doc_id): {}", offset_of!(TantivyResult, doc_id));
        println!("  offset(score): {}", offset_of!(TantivyResult, score));
        println!("  offset(highlight): {}", offset_of!(TantivyResult, highlight));
        println!("  offset(doc_id_len): {}", offset_of!(TantivyResult, doc_id_len));
        println!("  offset(highlight_len): {}", offset_of!(TantivyResult, highlight_len));
        println!();

        println!("TantivyAggregationResult:");
        println!("  size: {}", mem::size_of::<TantivyAggregationResult>());
        println!("  offset(key): {}", offset_of!(TantivyAggregationResult, key));
        println!("  offset(count): {}", offset_of!(TantivyAggregationResult, count));
        println!("  offset(key_len): {}", offset_of!(TantivyAggregationResult, key_len));
        println!();

        println!("TantivySuggestion:");
        println!("  size: {}", mem::size_of::<TantivySuggestion>());
        println!("  offset(text): {}", offset_of!(TantivySuggestion, text));
        println!("  offset(score): {}", offset_of!(TantivySuggestion, score));
        println!("  offset(text_len): {}", offset_of!(TantivySuggestion, text_len));
        println!();

        println!("DocField:");
        println!("  size: {}", mem::size_of::<DocField>());
        println!("  offset(key): {}", offset_of!(DocField, key));
        println!("  offset(value): {}", offset_of!(DocField, value));
        println!();

        println!("BatchDocument:");
        println!("  size: {}", mem::size_of::<BatchDocument>());
        println!("  offset(doc_id): {}", offset_of!(BatchDocument, doc_id));
        println!("  offset(fields): {}", offset_of!(BatchDocument, fields));
        println!("  offset(num_fields): {}", offset_of!(BatchDocument, num_fields));
        println!();

        println!("Pointer size (usize): {}", mem::size_of::<usize>());
    }

    #[test]
    fn test_sanitize_error_message_simple_path() {
        let msg = "Failed to open index at /var/lib/tantivy/index";
        let sanitized = sanitize_error_message(msg);

        #[cfg(debug_assertions)]
        assert_eq!(sanitized, "Failed to open index at /var/lib/tantivy/index");

        #[cfg(not(debug_assertions))]
        assert_eq!(sanitized, "Failed to open index at <path>");
    }

    #[test]
    fn test_sanitize_error_message_windows_path() {
        let msg = "Error reading file at /home/user/tantivy/data/index";
        let sanitized = sanitize_error_message(msg);

        #[cfg(debug_assertions)]
        assert_eq!(sanitized, "Error reading file at /home/user/tantivy/data/index");

        #[cfg(not(debug_assertions))]
        assert_eq!(sanitized, "Error reading file at <path>");
    }

    #[test]
    fn test_sanitize_error_message_windows_drive_path() {
        let msg = "Error reading file at C:\\Users\\alice\\index\\meta.json";
        let sanitized = sanitize_error_message(msg);

        #[cfg(debug_assertions)]
        assert_eq!(sanitized, "Error reading file at C:\\Users\\alice\\index\\meta.json");

        #[cfg(not(debug_assertions))]
        assert_eq!(sanitized, "Error reading file at <path>");
    }

    #[test]
    fn test_sanitize_error_message_windows_forward_slash_path() {
        let msg = "Cannot open C:/Users/alice/index";
        let sanitized = sanitize_error_message(msg);

        #[cfg(debug_assertions)]
        assert_eq!(sanitized, "Cannot open C:/Users/alice/index");

        #[cfg(not(debug_assertions))]
        assert_eq!(sanitized, "Cannot open <path>");
    }

    #[test]
    fn test_sanitize_error_message_unc_path() {
        let msg = "Cannot open \\\\server\\share\\tantivy\\index";
        let sanitized = sanitize_error_message(msg);

        #[cfg(debug_assertions)]
        assert_eq!(sanitized, "Cannot open \\\\server\\share\\tantivy\\index");

        #[cfg(not(debug_assertions))]
        assert_eq!(sanitized, "Cannot open <path>");
    }

    #[test]
    fn test_sanitize_does_not_corrupt_non_path_slashes() {
        assert_eq!(
            sanitize_error_message("HTTP/2 error while streaming"),
            "HTTP/2 error while streaming"
        );
        assert_eq!(sanitize_error_message("use and/or to combine"), "use and/or to combine");
        assert_eq!(sanitize_error_message("C: is not a path"), "C: is not a path");
    }

    #[test]
    fn test_sanitize_trailing_punctuation() {
        let msg = "Failed at /var/lib/index.";
        let sanitized = sanitize_error_message(msg);

        #[cfg(debug_assertions)]
        assert_eq!(sanitized, "Failed at /var/lib/index.");

        #[cfg(not(debug_assertions))]
        assert_eq!(sanitized, "Failed at <path>.");
    }

    #[test]
    fn test_sanitize_error_message_multiple_paths() {
        let msg = "Index at /var/lib/tantivy/index failed, trying /tmp/backup";
        let sanitized = sanitize_error_message(msg);

        #[cfg(debug_assertions)]
        assert_eq!(sanitized, "Index at /var/lib/tantivy/index failed, trying /tmp/backup");

        #[cfg(not(debug_assertions))]
        assert_eq!(sanitized, "Index at <path> failed, trying <path>");
    }

    #[test]
    fn test_sanitize_error_message_no_path() {
        let msg = "Invalid configuration provided";
        let sanitized = sanitize_error_message(msg);

        assert_eq!(sanitized, "Invalid configuration provided");
    }

    #[test]
    fn test_sanitize_error_message_empty_path() {
        let msg = "Error at / with no directory";
        let sanitized = sanitize_error_message(msg);

        #[cfg(debug_assertions)]
        assert_eq!(sanitized, "Error at / with no directory");

        #[cfg(not(debug_assertions))]
        assert_eq!(sanitized, "Error at / with no directory");
    }

    #[test]
    fn test_sanitize_error_message_path_with_quotes() {
        let msg = "Error at \"/var/lib/tantivy/index\"";
        let sanitized = sanitize_error_message(msg);

        #[cfg(debug_assertions)]
        assert_eq!(sanitized, "Error at \"/var/lib/tantivy/index\"");

        #[cfg(not(debug_assertions))]
        assert_eq!(sanitized, "Error at \"<path>\"");
    }

    #[test]
    fn test_sanitize_error_message_path_with_colon() {
        let msg = "Failed at /path/to/index: Error occurred";
        let sanitized = sanitize_error_message(msg);

        #[cfg(debug_assertions)]
        assert_eq!(sanitized, "Failed at /path/to/index: Error occurred");

        #[cfg(not(debug_assertions))]
        assert_eq!(sanitized, "Failed at <path>: Error occurred");
    }

    #[test]
    fn test_sanitize_error_message_with_whitespace() {
        let msg = "Error at /var/lib/tantivy/index space after path";
        let sanitized = sanitize_error_message(msg);

        #[cfg(debug_assertions)]
        assert_eq!(sanitized, "Error at /var/lib/tantivy/index space after path");

        #[cfg(not(debug_assertions))]
        assert_eq!(sanitized, "Error at <path> space after path");
    }

    #[test]
    fn test_sanitize_error_message_no_leading_slash() {
        let msg = "Error: could not open path relative/path/index";
        let sanitized = sanitize_error_message(msg);

        assert_eq!(sanitized, "Error: could not open path relative/path/index");
    }

    #[test]
    fn test_sanitize_flag_debug_builds() {
        #[cfg(debug_assertions)]
        const {
            assert!(!SANITIZE_ERRORS, "Debug builds should not sanitize errors");
        }

        #[cfg(not(debug_assertions))]
        const {
            assert!(SANITIZE_ERRORS, "Release builds should sanitize errors");
        }
    }

    #[test]
    fn test_create_error_string_logs_to_stderr() {
        let _ = create_error_string("Test error message");
    }

    #[test]
    fn test_sanitize_preserves_non_path_content() {
        let msg = "Failed to open index at /var/lib/tantivy/index: Permission denied";
        let sanitized = sanitize_error_message(msg);

        #[cfg(debug_assertions)]
        assert_eq!(sanitized, "Failed to open index at /var/lib/tantivy/index: Permission denied");

        #[cfg(not(debug_assertions))]
        assert_eq!(sanitized, "Failed to open index at <path>: Permission denied");
    }

    #[test]
    fn test_sanitize_with_deep_path() {
        let msg = "Error at /usr/local/lib/tantivy/data/backup/index";
        let sanitized = sanitize_error_message(msg);

        #[cfg(debug_assertions)]
        assert_eq!(sanitized, "Error at /usr/local/lib/tantivy/data/backup/index");

        #[cfg(not(debug_assertions))]
        assert_eq!(sanitized, "Error at <path>");
    }

    #[test]
    fn test_validate_open_config_accepts_defaults() {
        assert!(validate_open_config(4, 100_000_000, 50_000_000).is_ok());
        assert!(validate_open_config(1, MIN_WRITER_MEMORY_BUDGET, 0).is_ok());
        assert!(validate_open_config(
            MAX_NUM_THREADS,
            MAX_NUM_THREADS * MIN_WRITER_MEMORY_PER_THREAD,
            MAX_READER_MEMORY_BUDGET
        )
        .is_ok());
    }

    #[test]
    fn test_validate_open_config_rejects_bad_thread_counts() {
        assert!(validate_open_config(0, 100_000_000, 50_000_000).is_err());
        assert!(validate_open_config(MAX_NUM_THREADS + 1, 100_000_000, 50_000_000).is_err());
    }

    #[test]
    fn test_validate_open_config_rejects_bad_writer_budget() {
        // Below the absolute minimum.
        assert!(validate_open_config(1, MIN_WRITER_MEMORY_BUDGET - 1, 50_000_000).is_err());
        // Above the absolute maximum.
        assert!(validate_open_config(1, MAX_WRITER_MEMORY_BUDGET + 1, 50_000_000).is_err());
        // Meets the absolute minimum but leaves too little per thread.
        assert!(validate_open_config(8, MIN_WRITER_MEMORY_BUDGET, 50_000_000).is_err());
    }

    #[test]
    fn test_validate_open_config_rejects_huge_reader_budget() {
        assert!(validate_open_config(4, 100_000_000, MAX_READER_MEMORY_BUDGET + 1).is_err());
    }

    #[test]
    fn test_redact_value_keeps_short_values() {
        assert_eq!(redact_value("42"), "42");
        assert_eq!(redact_value(""), "");
    }

    #[test]
    fn test_redact_value_truncates_long_values() {
        let long = "secret-document-body ".repeat(100);
        let redacted = redact_value(&long);

        assert!(!redacted.contains(&long));
        assert!(redacted.contains("..."));
        assert!(redacted.contains(&format!("{} bytes total", long.len())));
        assert!(redacted.chars().count() < 100);
    }

    #[test]
    fn test_redact_value_does_not_split_utf8() {
        let value = "é".repeat(MAX_VALUE_IN_ERROR_MESSAGE + 5);
        let redacted = redact_value(&value);

        assert!(redacted.starts_with(&"é".repeat(MAX_VALUE_IN_ERROR_MESSAGE)));
    }

    #[test]
    fn test_truncate_for_log_bounds_message() {
        assert_eq!(truncate_for_log("short"), "short");

        let long = "x".repeat(MAX_LOGGED_ERROR_LENGTH + 100);
        let logged = truncate_for_log(&long);

        assert!(logged.len() <= MAX_LOGGED_ERROR_LENGTH + 64);
        assert!(logged.ends_with("bytes total]"));
    }

    #[test]
    fn test_add_field_to_doc_truncates_value_in_error() {
        let mut builder = Schema::builder();
        builder.add_u64_field("count", INDEXED | STORED);
        let schema = builder.build();
        let mut doc = tantivy::doc!();
        let long_value = "x".repeat(10_000);

        let err = add_field_to_doc(&mut doc, &schema, "count", &long_value, None).unwrap_err();

        assert!(!err.contains(&long_value));
        assert!(err.contains("..."));
        assert!(err.len() < 256, "unexpected error length: {}", err.len());
    }

    #[test]
    fn test_index_open_rejects_invalid_config_before_touching_disk() {
        let dir =
            std::env::temp_dir().join(format!("tantivy-c-invalid-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let path = CString::new(dir.to_str().unwrap()).unwrap();
        let config = TantivyConfig {
            index_path: path.as_ptr(),
            reader_memory_budget_bytes: 50_000_000,
            writer_memory_budget_bytes: 1_000,
            num_threads: 4,
            schema_json: std::ptr::null(),
        };

        let mut err: *mut c_char = std::ptr::null_mut();
        let handle = unsafe { tantivy_index_open(&config, &mut err) };

        assert!(handle.is_null());
        assert!(!err.is_null());

        let message = unsafe { CStr::from_ptr(err) }.to_str().unwrap().to_string();
        unsafe { tantivy_error_free(err) };

        assert!(message.contains("writer_memory_budget_bytes"), "unexpected error: {message}");
        assert!(!dir.exists(), "validation must run before the directory is created");
    }

    #[test]
    fn test_validate_doc_id() {
        assert!(validate_doc_id("doc-1").is_ok());
        assert!(validate_doc_id("").is_err());

        let too_long = "x".repeat(MAX_DOC_ID_LENGTH + 1);
        assert!(validate_doc_id(&too_long).is_err());
    }

    #[test]
    fn test_add_field_to_doc_rejects_invalid_bool() {
        let mut builder = Schema::builder();
        builder.add_bool_field("active", INDEXED | STORED);
        let schema = builder.build();
        let mut doc = tantivy::doc!();

        assert!(add_field_to_doc(&mut doc, &schema, "active", "maybe", None).is_err());
        assert!(add_field_to_doc(&mut doc, &schema, "active", "TRUE", None).is_ok());
        assert!(add_field_to_doc(&mut doc, &schema, "active", "0", None).is_ok());
    }

    #[test]
    fn test_check_aggregation_doc_limit() {
        assert!(check_aggregation_doc_limit(0).is_ok());
        assert!(check_aggregation_doc_limit(MAX_AGGREGATION_DOCS).is_ok());

        let err = check_aggregation_doc_limit(MAX_AGGREGATION_DOCS + 1).unwrap_err();
        assert!(err.to_string().contains("exceeding the maximum"));
    }

    #[test]
    fn test_fast_field_first_str_reads_value_without_stored_field() {
        let mut builder = Schema::builder();
        // Deliberately not stored: reading this value must use the fast field.
        builder.add_text_field("id", text_field_options(false, false, STRING, true));
        let schema = builder.build();
        let index = Index::create_in_ram(schema.clone());
        let mut writer = index.writer(50_000_000).unwrap();
        let id = schema.get_field("id").unwrap();

        let mut doc = tantivy::doc!();
        doc.add_text(id, "doc-fast");
        writer.add_document(doc).unwrap();
        writer.commit().unwrap();

        let reader = index.reader().unwrap();
        let searcher = reader.searcher();
        let top = searcher
            .search(&tantivy::query::AllQuery, &TopDocs::with_limit(1).order_by_score())
            .unwrap();
        let address = top[0].1;

        let mut columns = std::collections::HashMap::new();

        assert_eq!(
            fast_field_first_str(&searcher, &mut columns, "id", address).as_deref(),
            Some("doc-fast")
        );
        // A field without a fast column must return None so callers can fall back.
        let mut missing_columns = std::collections::HashMap::new();
        assert!(fast_field_first_str(&searcher, &mut missing_columns, "missing", address).is_none());
    }

    #[test]
    fn test_stored_field_first_str_fallback() {
        let mut builder = Schema::builder();
        // Stored only, with no fast field, mimicking an older index.
        builder.add_text_field("id", STORED);
        let schema = builder.build();
        let index = Index::create_in_ram(schema.clone());
        let mut writer = index.writer(50_000_000).unwrap();
        let id = schema.get_field("id").unwrap();

        let mut doc = tantivy::doc!();
        doc.add_text(id, "doc-stored");
        writer.add_document(doc).unwrap();
        writer.commit().unwrap();

        let reader = index.reader().unwrap();
        let searcher = reader.searcher();
        let top = searcher
            .search(&tantivy::query::AllQuery, &TopDocs::with_limit(1).order_by_score())
            .unwrap();
        let address = top[0].1;

        let mut columns = std::collections::HashMap::new();

        assert!(fast_field_first_str(&searcher, &mut columns, "id", address).is_none());
        assert_eq!(stored_field_first_str(&searcher, id, address).as_deref(), Some("doc-stored"));
    }

    #[test]
    fn test_aggregate_terms_scan_counts_all_and_multi_valued() {
        let mut builder = Schema::builder();
        builder.add_text_field("labels", STRING | STORED); // deliberately not fast
        let schema = builder.build();
        let index = Index::create_in_ram(schema.clone());
        let mut writer = index.writer(50_000_000).unwrap();
        let field = schema.get_field("labels").unwrap();

        for _ in 0..10 {
            let mut doc = tantivy::doc!();
            doc.add_text(field, "red");
            doc.add_text(field, "blue");
            writer.add_document(doc).unwrap();
        }

        for _ in 0..5 {
            let mut doc = tantivy::doc!();
            doc.add_text(field, "red");
            writer.add_document(doc).unwrap();
        }

        writer.commit().unwrap();

        let reader = index.reader().unwrap();
        let searcher = reader.searcher();

        let results = aggregate_terms_scan(&searcher, &tantivy::query::AllQuery, field, 2).unwrap();

        assert_eq!(results, vec![("red".to_string(), 15), ("blue".to_string(), 10)]);

        let top = aggregate_terms_scan(&searcher, &tantivy::query::AllQuery, field, 1).unwrap();

        assert_eq!(top, vec![("red".to_string(), 15)]);
    }

    #[test]
    fn test_parse_query_or_error_reports_invalid_queries() {
        let schema = email_schema();
        let index = Index::create_in_ram(schema.clone());
        let default_fields = vec![schema.get_field(DEFAULT_SEARCH_FIELD_SUBJECT).unwrap()];
        let query_parser = QueryParser::for_index(&index, default_fields);

        // Valid queries, including field-specific searches on non-default fields.
        assert!(parse_query_or_error(&query_parser, "hello").is_ok());
        assert!(parse_query_or_error(&query_parser, "subject:hello").is_ok());
        assert!(parse_query_or_error(&query_parser, "from:alice@example.com").is_ok());

        // Unknown fields and malformed syntax must not look like "no matches".
        let unknown = parse_query_or_error(&query_parser, "nosuch:hello").unwrap_err();
        assert!(unknown.contains("Field does not exist"));

        assert!(parse_query_or_error(&query_parser, "subject:[").is_err());
        assert!(parse_query_or_error(&query_parser, "(((").is_err());
    }

    #[test]
    fn test_search_and_get_doc_report_string_lengths() {
        let schema = email_schema();
        let index = Index::create_in_ram(schema.clone());
        let mut writer = index.writer(50_000_000).unwrap();

        let id_field = schema.get_field("id").unwrap();
        let subject_field = schema.get_field("subject").unwrap();

        let mut doc = tantivy::doc!();
        doc.add_text(id_field, "doc-len");
        doc.add_text(subject_field, "hello");
        writer.add_document(doc).unwrap();
        writer.commit().unwrap();

        let reader = index.reader().unwrap();
        let query_parser = QueryParser::for_index(&index, vec![subject_field]);
        let mut wrapper = TantivyIndexWrapper {
            index,
            reader,
            writer,
            schema,
            default_search_fields: vec![subject_field],
            query_parser,
            pending_changes: false,
        };

        // Search results must report the exact byte length of the doc ID.
        let mut results: *mut TantivyResult = std::ptr::null_mut();
        let mut num_results: size_t = 0;
        let mut err: *mut c_char = std::ptr::null_mut();
        let query = CString::new("hello").unwrap();

        let rc = unsafe {
            tantivy_index_search(
                &mut wrapper,
                query.as_ptr(),
                10,
                0,
                &mut results,
                &mut num_results,
                &mut err,
            )
        };

        assert_eq!(rc, 0);
        assert!(err.is_null());
        assert_eq!(num_results, 1);

        let result = unsafe { &*results };
        assert_eq!(result.doc_id_len, "doc-len".len());
        assert_eq!(unsafe { CStr::from_ptr(result.doc_id) }.to_str().unwrap(), "doc-len");
        unsafe { tantivy_result_free(results, num_results) };

        // get_doc must report the JSON length alongside the pointer.
        let doc_id = CString::new("doc-len").unwrap();
        let mut json_len: size_t = 0;
        let mut err: *mut c_char = std::ptr::null_mut();

        let json_ptr = unsafe {
            tantivy_index_get_doc(&mut wrapper, doc_id.as_ptr(), &mut json_len, &mut err)
        };

        assert!(!json_ptr.is_null());
        assert!(err.is_null());

        let json = unsafe { CStr::from_ptr(json_ptr) }.to_str().unwrap();
        assert_eq!(json_len, json.len());
        assert!(json.contains("\"id\":\"doc-len\""));

        unsafe { tantivy_string_free(json_ptr) };
    }

    #[test]
    fn test_add_docs_batch_rejects_unsafe_batches() {
        let schema = email_schema();
        let index = Index::create_in_ram(schema.clone());
        let reader = index.reader().unwrap();
        let writer = index.writer(50_000_000).unwrap();
        let query_parser = QueryParser::for_index(&index, Vec::new());
        let mut wrapper = TantivyIndexWrapper {
            index,
            reader,
            writer,
            schema,
            default_search_fields: Vec::new(),
            query_parser,
            pending_changes: false,
        };

        // Oversized batch: rejected before the array is dereferenced.
        let mut err: *mut c_char = std::ptr::null_mut();
        let rc = unsafe {
            tantivy_index_add_docs_batch(
                &mut wrapper,
                std::ptr::NonNull::<BatchDocument>::dangling().as_ptr(),
                MAX_BATCH_DOCS + 1,
                &mut err,
            )
        };
        assert_eq!(rc, -1);
        assert!(!err.is_null());
        unsafe { tantivy_error_free(err) };

        // Null documents array with a non-zero length.
        let mut err: *mut c_char = std::ptr::null_mut();
        let rc =
            unsafe { tantivy_index_add_docs_batch(&mut wrapper, std::ptr::null(), 1, &mut err) };
        assert_eq!(rc, -1);
        assert!(!err.is_null());
        unsafe { tantivy_error_free(err) };

        // Null fields pointer with a non-zero field count.
        let id = CString::new("doc").unwrap();
        let batch_doc =
            BatchDocument { doc_id: id.as_ptr(), fields: std::ptr::null(), num_fields: 1 };
        let mut err: *mut c_char = std::ptr::null_mut();
        let rc = unsafe { tantivy_index_add_docs_batch(&mut wrapper, &batch_doc, 1, &mut err) };
        assert_eq!(rc, -1);
        assert!(!err.is_null());
        unsafe { tantivy_error_free(err) };
    }

    #[test]
    fn test_add_docs_batch_validation_is_atomic() {
        let schema = email_schema();
        let index = Index::create_in_ram(schema.clone());
        let reader = index.reader().unwrap();
        let writer = index.writer(50_000_000).unwrap();
        let query_parser = QueryParser::for_index(&index, Vec::new());
        let mut wrapper = TantivyIndexWrapper {
            index,
            reader,
            writer,
            schema,
            default_search_fields: Vec::new(),
            query_parser,
            pending_changes: false,
        };

        let valid_id = CString::new("valid-1").unwrap();
        let valid_key = CString::new("subject").unwrap();
        let valid_value = CString::new("hello").unwrap();
        let valid_fields = [DocField { key: valid_key.as_ptr(), value: valid_value.as_ptr() }];

        let bad_id = CString::new("bad-1").unwrap();
        // `size` is a u64 field, so a non-numeric value fails validation.
        let bad_key = CString::new("size").unwrap();
        let bad_value = CString::new("not-a-number").unwrap();
        let bad_fields = [DocField { key: bad_key.as_ptr(), value: bad_value.as_ptr() }];

        let batch = [
            BatchDocument {
                doc_id: valid_id.as_ptr(),
                fields: valid_fields.as_ptr(),
                num_fields: 1,
            },
            BatchDocument { doc_id: bad_id.as_ptr(), fields: bad_fields.as_ptr(), num_fields: 1 },
        ];

        let mut err: *mut c_char = std::ptr::null_mut();
        let rc = unsafe { tantivy_index_add_docs_batch(&mut wrapper, batch.as_ptr(), 2, &mut err) };

        // The whole batch is rejected: the valid first document is not queued.
        assert_eq!(rc, -1);
        assert!(!wrapper.pending_changes);
        assert!(!err.is_null());
        unsafe { tantivy_error_free(err) };
    }

    #[test]
    fn test_document_to_json_map_preserves_multi_valued_fields() {
        let mut builder = Schema::builder();
        builder.add_text_field("labels", STRING | STORED);
        builder.add_text_field("subject", STRING | STORED);
        let schema = builder.build();
        let labels = schema.get_field("labels").unwrap();
        let subject = schema.get_field("subject").unwrap();

        let mut doc = tantivy::doc!();
        doc.add_text(subject, "hello");
        doc.add_text(labels, "a");
        doc.add_text(labels, "b");

        let map = document_to_json_map(&doc, &schema);

        assert_eq!(map.get("subject"), Some(&serde_json::Value::String("hello".to_string())));
        assert_eq!(map.get("labels"), Some(&serde_json::json!(["a", "b"])));
    }

    #[test]
    fn test_document_to_json_map_does_not_overwrite_score_field() {
        let mut builder = Schema::builder();
        builder.add_text_field("score", STRING | STORED);
        let schema = builder.build();
        let score_field = schema.get_field("score").unwrap();

        let mut doc = tantivy::doc!();
        doc.add_text(score_field, "user-provided-score");

        let map = document_to_json_map(&doc, &schema);

        assert_eq!(
            map.get("score"),
            Some(&serde_json::Value::String("user-provided-score".to_string()))
        );
    }

    #[test]
    fn test_schema_fast_field_defaults() {
        let json = r#"{
            "fields": [
                {"name": "id", "type": "string"},
                {"name": "body", "type": "text"},
                {"name": "count", "type": "u64"},
                {"name": "flag", "type": "bool"}
            ]
        }"#;
        let (schema, _) = build_schema_from_json(json).unwrap();
        let is_fast =
            |name: &str| schema.get_field_entry(schema.get_field(name).unwrap()).is_fast();

        assert!(is_fast("id"));
        assert!(is_fast("count"));
        assert!(is_fast("flag"));
        assert!(!is_fast("body"));
    }

    #[test]
    fn test_schema_fast_flag_overrides_defaults() {
        let json = r#"{
            "fields": [
                {"name": "id", "type": "string", "fast": false},
                {"name": "body", "type": "text", "fast": true},
                {"name": "count", "type": "u64", "fast": false}
            ]
        }"#;
        let (schema, _) = build_schema_from_json(json).unwrap();
        let is_fast =
            |name: &str| schema.get_field_entry(schema.get_field(name).unwrap()).is_fast();

        assert!(!is_fast("id"));
        assert!(is_fast("body"));
        assert!(!is_fast("count"));
    }

    #[test]
    fn test_email_schema_does_not_make_full_text_fields_fast() {
        let schema = email_schema();
        let is_fast =
            |name: &str| schema.get_field_entry(schema.get_field(name).unwrap()).is_fast();

        assert!(is_fast("id"));
        assert!(is_fast("mailbox"));
        assert!(!is_fast(DEFAULT_SEARCH_FIELD_SUBJECT));
        assert!(!is_fast(DEFAULT_SEARCH_FIELD_BODY));
    }

    #[test]
    fn test_schema_rejects_unknown_field_option() {
        let json = r#"{"fields":[{"name":"title","type":"text","indxed":false}]}"#;
        let err = build_schema_from_json(json).unwrap_err();

        assert!(err.contains("unknown field"), "unexpected error: {err}");
        assert!(err.contains("indxed"), "unexpected error: {err}");
    }

    #[test]
    fn test_schema_rejects_unknown_top_level_key() {
        let json = r#"{"feilds":[],"fields":[{"name":"id","type":"string"}]}"#;
        let err = build_schema_from_json(json).unwrap_err();

        assert!(err.contains("unknown field"), "unexpected error: {err}");
        assert!(err.contains("feilds"), "unexpected error: {err}");
    }

    #[test]
    fn test_resolve_default_search_fields_rejects_partial_match() {
        let mut builder = Schema::builder();
        builder.add_text_field("title", TEXT | STORED);
        let schema = builder.build();
        let requested = vec!["title".to_string(), "missing".to_string()];

        let err = resolve_default_search_fields(&schema, &requested).unwrap_err();

        assert!(err.contains("missing"), "unexpected error: {err}");
    }

    #[test]
    fn test_resolve_default_search_fields_falls_back_when_empty() {
        let mut builder = Schema::builder();
        builder.add_text_field("title", TEXT | STORED);
        let schema = builder.build();
        let field = schema.get_field("title").unwrap();

        let fields = resolve_default_search_fields(&schema, &[]).unwrap();

        assert_eq!(fields, vec![field]);
    }

    #[test]
    fn test_resolve_default_search_fields_uses_complete_list() {
        let mut builder = Schema::builder();
        builder.add_text_field("title", TEXT | STORED);
        builder.add_text_field("body", TEXT | STORED);
        let schema = builder.build();
        let body = schema.get_field("body").unwrap();
        let requested = vec!["body".to_string()];

        let fields = resolve_default_search_fields(&schema, &requested).unwrap();

        assert_eq!(fields, vec![body]);
    }
}
