#![no_main]

use libfuzzer_sys::fuzz_target;
use syntaxmate::{Catalog, Highlighter};

/// Languages tokenized per input: a bundle may declare 4,096.
const MAX_LANGUAGES: usize = 8;

const SAMPLE: &str = "{\"key\": [1, -2.5e3, true, null], \"s\": \"a\\u0041\"}\n\
    fn main() -> Result<(), E> { let x = r#\"raw\"#; x?; } // c\n";

fuzz_target!(|data: &[u8]| {
    // Validation decodes every grammar, so anything that loads must also
    // highlight without panicking or exceeding the documented limits.
    let Ok(catalog) = Catalog::from_bytes(data) else {
        return;
    };
    let _ = catalog.licenses();
    let _ = catalog.detect(None, SAMPLE);
    let highlighter = Highlighter::new(&catalog);
    for language in catalog.languages().into_iter().take(MAX_LANGUAGES) {
        let _ = catalog.detect_path(format!("file.{language}"));
        if let Ok(document) = highlighter.tokenize(language, SAMPLE) {
            for line in document.lines() {
                for token in line.tokens() {
                    for _ in token.scopes() {}
                }
            }
        }
    }
});
