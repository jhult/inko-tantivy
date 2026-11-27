// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// C ABI layouts shared by lib.rs and build.rs.
//
// This file is included by both crates:
// - `lib.rs` uses the structs for the exported FFI functions.
// - `build.rs` uses `size_of!`/`offset_of!` to generate the matching Inko
//   constants, so the layouts have a single source of truth.

// Configuration structure
#[repr(C)]
pub struct TantivyConfig {
    pub index_path: *const core::ffi::c_char,
    pub reader_memory_budget_bytes: usize,
    pub writer_memory_budget_bytes: usize,
    pub num_threads: usize,
    // JSON string defining schema fields. If NULL, uses default email schema.
    // Format: {"fields": [{"name": "field_name", "type": "text|string|u64|i64|f64|bool", "indexed": true, "stored": true, "fast": false}], "default_search_fields": ["field1", "field2"]}
    // "fast" is optional: string/numeric fields default to true, text fields to false.
    pub schema_json: *const core::ffi::c_char,
}

const _: () = {
    assert!(std::mem::size_of::<TantivyConfig>() == 40, "TantivyConfig size mismatch");
    assert!(
        std::mem::offset_of!(TantivyConfig, index_path) == 0,
        "TantivyConfig index_path offset mismatch"
    );
    assert!(
        std::mem::offset_of!(TantivyConfig, reader_memory_budget_bytes) == 8,
        "TantivyConfig reader_memory_budget_bytes offset mismatch"
    );
    assert!(
        std::mem::offset_of!(TantivyConfig, writer_memory_budget_bytes) == 16,
        "TantivyConfig writer_memory_budget_bytes offset mismatch"
    );
    assert!(
        std::mem::offset_of!(TantivyConfig, num_threads) == 24,
        "TantivyConfig num_threads offset mismatch"
    );
    assert!(
        std::mem::offset_of!(TantivyConfig, schema_json) == 32,
        "TantivyConfig schema_json offset mismatch"
    );
};

// Document field structure
#[repr(C)]
pub struct DocField {
    pub key: *const core::ffi::c_char,
    pub value: *const core::ffi::c_char,
}

const _: () = {
    assert!(std::mem::size_of::<DocField>() == 16, "DocField size mismatch");
    assert!(std::mem::offset_of!(DocField, key) == 0, "DocField key offset mismatch");
    assert!(std::mem::offset_of!(DocField, value) == 8, "DocField value offset mismatch");
};

// Batch document structure
#[repr(C)]
pub struct BatchDocument {
    pub doc_id: *const core::ffi::c_char,
    pub fields: *const DocField,
    pub num_fields: usize,
}

const _: () = {
    assert!(std::mem::size_of::<BatchDocument>() == 24, "BatchDocument size mismatch");
    assert!(
        std::mem::offset_of!(BatchDocument, doc_id) == 0,
        "BatchDocument doc_id offset mismatch"
    );
    assert!(
        std::mem::offset_of!(BatchDocument, fields) == 8,
        "BatchDocument fields offset mismatch"
    );
    assert!(
        std::mem::offset_of!(BatchDocument, num_fields) == 16,
        "BatchDocument num_fields offset mismatch"
    );
};

// Search result structure
#[repr(C)]
pub struct TantivyResult {
    pub doc_id: *mut core::ffi::c_char,
    // Byte length of `doc_id` (excluding the NUL terminator), placed next to the
    // pointer so the Inko side can copy without scanning for NUL.
    pub doc_id_len: usize,
    pub score: f32,
    pub highlight: *mut core::ffi::c_char,
    pub highlight_len: usize,
}

const _: () = {
    assert!(std::mem::size_of::<TantivyResult>() == 40, "TantivyResult size mismatch");
    assert!(
        std::mem::offset_of!(TantivyResult, doc_id) == 0,
        "TantivyResult doc_id offset mismatch"
    );
    assert!(
        std::mem::offset_of!(TantivyResult, doc_id_len) == 8,
        "TantivyResult doc_id_len offset mismatch"
    );
    assert!(
        std::mem::offset_of!(TantivyResult, score) == 16,
        "TantivyResult score offset mismatch"
    );
    assert!(
        std::mem::offset_of!(TantivyResult, highlight) == 24,
        "TantivyResult highlight offset mismatch"
    );
    assert!(
        std::mem::offset_of!(TantivyResult, highlight_len) == 32,
        "TantivyResult highlight_len offset mismatch"
    );
};

// Aggregation result structure
#[repr(C)]
pub struct TantivyAggregationResult {
    pub key: *mut core::ffi::c_char,
    // Byte length of `key` (excluding the NUL terminator).
    pub key_len: usize,
    pub count: u64,
}

const _: () = {
    assert!(
        std::mem::size_of::<TantivyAggregationResult>() == 24,
        "TantivyAggregationResult size mismatch"
    );
    assert!(
        std::mem::offset_of!(TantivyAggregationResult, key) == 0,
        "TantivyAggregationResult key offset mismatch"
    );
    assert!(
        std::mem::offset_of!(TantivyAggregationResult, key_len) == 8,
        "TantivyAggregationResult key_len offset mismatch"
    );
    assert!(
        std::mem::offset_of!(TantivyAggregationResult, count) == 16,
        "TantivyAggregationResult count offset mismatch"
    );
};

// Suggestion result structure
#[repr(C)]
pub struct TantivySuggestion {
    pub text: *mut core::ffi::c_char,
    // Byte length of `text` (excluding the NUL terminator).
    pub text_len: usize,
    pub score: f32,
}

const _: () = {
    assert!(
        std::mem::size_of::<TantivySuggestion>() == 24,
        "TantivySuggestion size mismatch"
    );
    assert!(
        std::mem::offset_of!(TantivySuggestion, text) == 0,
        "TantivySuggestion text offset mismatch"
    );
    assert!(
        std::mem::offset_of!(TantivySuggestion, text_len) == 8,
        "TantivySuggestion text_len offset mismatch"
    );
    assert!(
        std::mem::offset_of!(TantivySuggestion, score) == 16,
        "TantivySuggestion score offset mismatch"
    );
};
