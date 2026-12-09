//! Decoding limits for caller-supplied bundles and grammars.
//!
//! Each hostile input is a benign one that loads, with one parameter scaled
//! up: it must be rejected, or decoded, within a bounded heap. Bundles are
//! written by hand in the private, versioned `MRKB` v4 container and `CGIR`
//! v1 grammar IR (`src/grammars/bundle.rs`, `src/engine/grammar_ir.rs`).

use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
};

use syntaxmate::{
    BundleErrorKind, Catalog, Error, GrammarRegistry, Highlighter, Tokenizer, TokenizerOptions,
};

const MIB: usize = 1024 * 1024;

struct CountingAllocator;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards every call to `System` unchanged; only counts bytes.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let allocation = unsafe { System.alloc(layout) };
        if !allocation.is_null() {
            let live = LIVE_BYTES.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            PEAK_BYTES.fetch_max(live, Ordering::SeqCst);
        }
        allocation
    }

    unsafe fn dealloc(&self, allocation: *mut u8, layout: Layout) {
        unsafe { System.dealloc(allocation, layout) };
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::SeqCst);
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Held by every test: the allocation counters are process-wide.
fn exclusive() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Runs `f`, returning its result and the most heap it held at once beyond
/// what was live when it started.
fn peak_heap<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let start = LIVE_BYTES.load(Ordering::SeqCst);
    PEAK_BYTES.store(start, Ordering::SeqCst);
    let result = f();
    (result, PEAK_BYTES.load(Ordering::SeqCst) - start)
}

#[track_caller]
fn assert_invalid(result: syntaxmate::Result<Catalog>) {
    match result {
        Err(Error::Bundle(error)) => assert_eq!(error.kind(), BundleErrorKind::Invalid, "{error}"),
        other => panic!("expected an invalid bundle, got {:?}", other.map(|_| ())),
    }
}

/// Loads `bytes` and checks the `x` language highlights `x` as a keyword.
#[track_caller]
fn assert_loads(bytes: &[u8]) {
    let catalog = Catalog::from_bytes(bytes).unwrap();
    let document = Highlighter::new(&catalog).tokenize("x", "xx y").unwrap();
    assert!(document.status().is_complete());
    let first = &document.lines()[0].tokens()[0];
    assert_eq!(first.range(), 0..2);
    assert!(first.scopes().any(|scope| scope == "keyword.x"));
}

fn varint(out: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Shape of a crafted grammar's IR beyond its one `x+` keyword rule.
#[derive(Default)]
struct Ir {
    /// Strings appended to the table after the grammar's own three.
    extra_strings: Vec<Vec<u8>>,
    /// `fileTypes`, as table string IDs.
    file_types: Vec<u32>,
    /// Extra top-level `$self` references.
    self_refs: usize,
}

impl Ir {
    fn encode(&self) -> Vec<u8> {
        let mut out = b"CGIR".to_vec();
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        let mut strings = vec![&b"source.x"[..], b"x+", b"keyword.x"];
        strings.extend(self.extra_strings.iter().map(Vec::as_slice));
        varint(&mut out, strings.len() as u32);
        varint(&mut out, 3); // grammar strings
        for string in strings {
            varint(&mut out, string.len() as u32);
            out.extend_from_slice(string);
        }
        varint(&mut out, 0); // scope name
        out.extend_from_slice(&[0, 0]); // no display name or name
        varint(&mut out, self.file_types.len() as u32);
        for id in &self.file_types {
            varint(&mut out, *id);
        }
        out.extend_from_slice(&[0, 0, 0]); // no first line, selector, injectTo
        out.extend_from_slice(&[1, 1]); // patterns: ["x+"]
        out.extend_from_slice(&[1, 2]); // scope names: ["keyword.x"]
        // Rule 0: no local repository; match pattern 0, no captures, scope 0.
        out.extend_from_slice(&[1, 0, 0, 0, 0, 0, 1]);
        varint(&mut out, 0); // repository
        varint(&mut out, 1 + self.self_refs as u32);
        out.extend_from_slice(&[0, 0]); // rule 0
        out.extend(std::iter::repeat_n(2, self.self_refs));
        varint(&mut out, 0); // injections
        out
    }

    fn deflated(&self) -> Blob {
        let raw = self.encode();
        Blob {
            codec: 1,
            raw_len: raw.len() as u32,
            payload: miniz_oxide::deflate::compress_to_vec_zlib(&raw, 9),
        }
    }

    fn uncompressed(&self) -> Blob {
        let raw = self.encode();
        Blob {
            codec: 0,
            raw_len: raw.len() as u32,
            payload: raw,
        }
    }
}

struct Blob {
    codec: u32,
    raw_len: u32,
    payload: Vec<u8>,
}

/// A bundle with one language, `x` (`source.x`), and its strings, aliases,
/// licenses and blob records. String IDs: 0 `x`, 1 `source.x`, 2 `MIT`,
/// then `extra_strings`. `records` name blobs by index, so several records
/// may share one payload.
#[derive(Default)]
struct Spec {
    extra_strings: Vec<Vec<u8>>,
    aliases: Vec<u32>,
    licenses: Vec<[u32; 6]>,
    blobs: Vec<Blob>,
    records: Vec<usize>,
}

impl Spec {
    fn new(blob: Blob) -> Self {
        Self {
            licenses: vec![[0, 1, 1, 2, 2, 1]],
            blobs: vec![blob],
            records: vec![0],
            ..Self::default()
        }
    }

    fn encode(&self) -> Vec<u8> {
        fn u32s(values: &[u32]) -> Vec<u8> {
            values
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect()
        }

        let mut strings = vec![&b"x"[..], b"source.x", b"MIT"];
        strings.extend(self.extra_strings.iter().map(Vec::as_slice));
        let mut table = u32s(&[
            strings.len() as u32,
            strings.iter().map(|string| string.len() as u32).sum(),
        ]);
        let mut offset = 0;
        for string in &strings {
            table.extend_from_slice(&(offset as u32).to_le_bytes());
            offset += string.len();
        }
        for string in &strings {
            table.extend_from_slice(string);
        }

        // canonical, scope, blob, license, no first line, aliases,
        // extensions, basenames
        let mut languages = u32s(&[1, 0, 1, 0, 0, u32::MAX, self.aliases.len() as u32]);
        languages.extend(u32s(&self.aliases));
        languages.extend(u32s(&[0, 0]));

        let records_end = 4 + 48 * self.records.len();
        let mut payload_offsets = Vec::new();
        let mut next = records_end;
        for blob in &self.blobs {
            payload_offsets.push(next);
            next += blob.payload.len();
        }
        let mut blobs = u32s(&[self.records.len() as u32]);
        for &index in &self.records {
            let blob = &self.blobs[index];
            blobs.extend(u32s(&[0, 1, blob.codec, 1, blob.raw_len]));
            blobs.extend_from_slice(&(payload_offsets[index] as u64).to_le_bytes());
            blobs.extend_from_slice(&(blob.payload.len() as u64).to_le_bytes());
            blobs.extend(u32s(&[1, 0, 0]));
        }
        for blob in &self.blobs {
            blobs.extend_from_slice(&blob.payload);
        }

        let mut licenses = u32s(&[self.licenses.len() as u32]);
        for license in &self.licenses {
            licenses.extend(u32s(license));
        }

        // Each grammar's closure is itself; no walk skeleton or
        // availability proof.
        let mut graphs = u32s(&[self.records.len() as u32]);
        for index in 0..self.records.len() as u32 {
            graphs.extend(u32s(&[1, index, u32::MAX, u32::MAX]));
        }

        container(vec![
            (3, table),
            (4, u32s(&[1, 1])),
            (5, languages),
            (6, blobs),
            (7, licenses),
            (8, graphs),
        ])
    }
}

fn container(sections: Vec<(u32, Vec<u8>)>) -> Vec<u8> {
    let mut out = b"MRKB".to_vec();
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&(sections.len() as u16).to_le_bytes());
    out.extend_from_slice(&[0; 24]); // hashes and reserved
    let mut offset = 32 + 24 * sections.len();
    for (id, bytes) in &sections {
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(offset as u64).to_le_bytes());
        out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        offset += bytes.len();
    }
    for (_, bytes) in sections {
        out.extend(bytes);
    }
    out
}

#[test]
fn crafted_bundles_load_when_benign() {
    let _guard = exclusive();
    assert_loads(&Spec::new(Ir::default().deflated()).encode());
    assert_loads(&Spec::new(Ir::default().uncompressed()).encode());
    let mut spec = Spec::new(Ir::default().deflated());
    spec.blobs.push(Ir::default().uncompressed());
    spec.records.push(1);
    assert_loads(&spec.encode());
}

#[test]
fn overlapping_blob_payloads_are_rejected_before_they_are_copied() {
    let _guard = exclusive();
    let ir = Ir {
        extra_strings: vec![vec![b'a'; MIB]],
        ..Ir::default()
    };
    let mut spec = Spec::new(ir.uncompressed());
    assert_loads(&spec.encode());
    // A thousand records sharing one 1 MiB payload decoded to 1 GiB.
    spec.records = vec![0; 1000];
    let bytes = spec.encode();
    let (result, peak) = peak_heap(|| Catalog::from_bytes(&bytes));
    assert_invalid(result);
    assert!(peak < 4 * MIB, "{peak}");
}

#[test]
fn uncompressed_payloads_must_match_their_recorded_length() {
    let _guard = exclusive();
    let mut blob = Ir::default().uncompressed();
    blob.raw_len += 1;
    assert_invalid(Catalog::from_bytes(&Spec::new(blob).encode()));

    // Over the 16 MiB grammar limit, which understating the length bypassed:
    // the grammar then decoded to over 500 MiB.
    let ir = Ir {
        self_refs: 17 * MIB,
        ..Ir::default()
    }
    .encode();
    for raw_len in [ir.len() as u32, 1] {
        let bytes = Spec::new(Blob {
            codec: 0,
            raw_len,
            payload: ir.clone(),
        })
        .encode();
        let (result, peak) = peak_heap(|| Catalog::from_bytes(&bytes));
        assert_invalid(result);
        assert!(peak < 4 * MIB, "{peak}");
    }
}

#[test]
fn metadata_string_copies_are_bounded() {
    let _guard = exclusive();
    // Aliases and licenses reference one 1 MiB string, stored once.
    let mut spec = Spec::new(Ir::default().deflated());
    spec.extra_strings = vec![vec![b'z'; MIB]];
    spec.aliases = vec![3; 3];
    spec.licenses = vec![[0, 3, 3, 3, 3, 3]; 2];
    assert_loads(&spec.encode());

    for hostile in [
        Spec {
            aliases: vec![3; 1000],
            ..Spec::new(Ir::default().deflated())
        },
        Spec {
            licenses: vec![[3; 6]; 1000],
            ..Spec::new(Ir::default().deflated())
        },
    ] {
        let bytes = Spec {
            extra_strings: vec![vec![b'z'; MIB]],
            ..hostile
        }
        .encode();
        assert!(bytes.len() < 2 * MIB);
        // Each reference decoded to its own copy: 1 GiB for aliases, 6 GiB
        // for licenses. Metadata is limited to 64 MiB.
        let (result, peak) = peak_heap(|| Catalog::from_bytes(&bytes));
        assert_invalid(result);
        assert!(peak < 72 * MIB, "{peak}");
    }
}

#[test]
fn compiled_grammar_string_copies_are_bounded() {
    let _guard = exclusive();
    let ir = |copies: usize| Ir {
        extra_strings: vec![vec![b'a'; 64 * 1024]],
        file_types: vec![3; copies],
        ..Ir::default()
    };
    assert_loads(&Spec::new(ir(4).deflated()).encode());
    // Under 1 KiB of bundle decoded to 1 GiB; a grammar's decoded heap is
    // limited to 64 MiB.
    let bytes = Spec::new(ir(16 * 1024).deflated()).encode();
    assert!(bytes.len() < 1024, "{}", bytes.len());
    let (result, peak) = peak_heap(|| Catalog::from_bytes(&bytes));
    assert_invalid(result);
    assert!(peak < 72 * MIB, "{peak}");
}

#[test]
fn compiled_grammar_small_items_are_bounded() {
    let _guard = exclusive();
    let empty_strings = |count: usize| Ir {
        extra_strings: vec![Vec::new(); count],
        ..Ir::default()
    };
    let self_refs = |count: usize| Ir {
        self_refs: count,
        ..Ir::default()
    };
    assert_loads(&Spec::new(empty_strings(1000).uncompressed()).encode());
    // A single `$self` include is a cycle but not a fan-out.
    assert_loads(&Spec::new(self_refs(1).uncompressed()).encode());
    // One byte of IR each, within the 16 MiB IR limit: an empty string
    // decodes to 32 bytes and a `$self` reference to 32, so millions of them
    // decoded to about 1 GiB. A grammar's decoded heap is limited to 64 MiB,
    // and declared counts are charged before storage is reserved.
    for (ir, limit) in [
        (empty_strings(3 * MIB), 72 * MIB),
        (self_refs(3 * MIB), 8 * MIB),
    ] {
        let bytes = Spec::new(ir.uncompressed()).encode();
        let (result, peak) = peak_heap(|| Catalog::from_bytes(&bytes));
        assert_invalid(result);
        assert!(peak < limit, "{peak}");
    }
}

/// Nested begin/`closing` rules whose `captures` hold the next level, or
/// explicit identical `beginCaptures` and end/while captures.
fn nested_captures(depth: usize, closing: &str, explicit: bool) -> String {
    let mut rule = r#"{"match":"c","name":"leaf.x"}"#.to_owned();
    for level in 0..depth {
        let capture = format!(r#"{{"1":{{"name":"group.{level}.x","patterns":[{rule}]}}}}"#);
        let captures = if explicit {
            let key = if closing == "end" {
                "endCaptures"
            } else {
                "whileCaptures"
            };
            format!(r#""beginCaptures":{capture},"{key}":{capture}"#)
        } else {
            format!(r#""captures":{capture}"#)
        };
        rule = format!(r#"{{"begin":"(a)","{closing}":"(b)","name":"meta.{level}.x",{captures}}}"#);
    }
    format!(r#"{{"scopeName":"source.x","patterns":[{rule}]}}"#)
}

fn tokens(grammar: &str, source: &str) -> Vec<(std::ops::Range<usize>, Vec<String>)> {
    let mut registry = GrammarRegistry::new();
    let root = registry.add_json(grammar).unwrap();
    let mut tokenizer = Tokenizer::new(&registry, root, TokenizerOptions::default()).unwrap();
    let document = tokenizer.tokenize(source);
    assert!(document.status().is_complete());
    document
        .lines()
        .iter()
        .flat_map(|line| line.tokens())
        .map(|token| (token.range(), token.scopes().map(str::to_owned).collect()))
        .collect()
}

#[test]
fn shared_default_captures_compile_once() {
    let _guard = exclusive();
    let source = "a c b\na\nb ac b";
    for closing in ["end", "while"] {
        // Explicit copies are compiled separately; sharing one compiled
        // default must not change the output.
        assert_eq!(
            tokens(&nested_captures(4, closing, false), source),
            tokens(&nested_captures(4, closing, true), source),
            "{closing}"
        );
        // A 1.5 KiB grammar compiled 2^24 copies of the innermost rule.
        let grammar = nested_captures(24, closing, false);
        let (output, peak) = peak_heap(|| tokens(&grammar, source));
        assert!(!output.is_empty());
        assert!(peak < 4 * MIB, "{closing}: {peak}");
    }
}
