use super::*;
use proptest::prelude::*;

fn texts(terms: Vec<Term>) -> Vec<String> {
    terms.into_iter().map(|term| term.text).collect()
}

fn document(text: &str) -> Vec<String> {
    texts(terms(text, Purpose::Document))
}

fn query(text: &str) -> Vec<String> {
    texts(terms(text, Purpose::Query))
}

fn positioned(text: &str, purpose: Purpose) -> Vec<(String, u32)> {
    terms(text, purpose)
        .into_iter()
        .map(|term| (term.text, term.position))
        .collect()
}

fn term(text: &str, position: u32) -> Term {
    Term {
        text: text.to_owned(),
        position,
    }
}

#[test]
fn words_split_at_unicode_boundaries_and_lowercase() {
    assert_eq!(
        document("Hello, World! Don't stop at 3.14 or e-mail."),
        [
            "hello", "world", "don't", "stop", "at", "3.14", "or", "e", "mail"
        ]
    );
}

#[test]
fn punctuation_and_space_alone_give_no_terms() {
    assert!(document("  ... -- !!").is_empty());
    assert!(document("").is_empty());
}

#[test]
fn combining_marks_stay_inside_their_word() {
    assert_eq!(document("हिन्दी भाषा"), ["हिन्दी", "भाषा"]);
    assert_eq!(document("Ünïcödé café"), ["ünïcödé", "café"]);
}

#[test]
fn a_hangul_word_becomes_pairs_and_single_syllables_in_a_document() {
    assert_eq!(
        document("서울에서 만나요"),
        [
            "서울", "울에", "에서", "서", "울", "에", "서", "만나", "나요", "만", "나", "요"
        ]
    );
}

#[test]
fn a_query_run_looks_for_its_pairs_or_its_one_character() {
    assert_eq!(query("서울에서"), ["서울", "울에", "에서"]);
    assert_eq!(query("집"), ["집"]);
}

#[test]
fn han_and_kana_without_spaces_form_one_run() {
    assert_eq!(
        query("東京都に行く"),
        ["東京", "京都", "都に", "に行", "行く"]
    );
    assert_eq!(query("カタカナ"), ["カタ", "タカ", "カナ"]);
}

#[test]
fn thai_lao_khmer_and_myanmar_runs_pair_their_grapheme_clusters() {
    assert_eq!(query("ภาษาไทย"), ["ภา", "าษ", "ษา", "าไ", "ไท", "ทย"]);
    assert_eq!(query("ก่อน"), ["ก\u{e48}อ", "อน"]);
    assert_eq!(query("ພາສາ"), ["ພາ", "າສ", "ສາ"]);
    assert_eq!(query("ភាសា"), ["ភាសា"]);
    assert_eq!(query("မြန်မာ"), ["မြန\u{103a}", "န\u{103a}မ", "မာ"]);
    assert_eq!(document("ไทย"), ["ไท", "ทย", "ไ", "ท", "ย"]);
}

#[test]
fn numbers_and_a_stray_mark_do_not_start_a_run() {
    assert_eq!(query("ปี ๒๕๖๗"), ["ปี", "๒๕๖๗"]);
    assert_eq!(query("a\u{e48}"), ["a\u{e48}"]);
    assert_eq!(document("a\u{e31}"), ["a\u{e31}"]);
    assert_eq!(document("ก\u{e31}a\u{e31}"), ["ก\u{e31}", "a\u{e31}"]);
}

#[test]
fn a_cluster_without_a_base_letter_separates_words() {
    assert_eq!(document("x \u{e31}ก"), ["x", "ก"]);
    assert_eq!(document("\u{e31}ก"), ["ก"]);
    assert_eq!(document("\u{301}abc"), ["abc"]);
    assert_eq!(document("ab\u{7}\u{301}cd"), ["ab", "cd"]);
    for text in ["x \u{e31}ก", " \u{e48}", "a \u{301}b", "\u{e31}"] {
        for term in document(text) {
            assert!(
                !term.chars().any(char::is_whitespace),
                "{term:?} from {text:?}"
            );
        }
    }
}

#[test]
fn a_word_starts_and_ends_at_a_character_that_is_a_letter_or_digit() {
    assert_eq!(document("क.가"), ["क", "가"]);
    assert_eq!(document("a.가"), ["a", "가"]);
    assert_eq!(document("가.a"), ["가", "a"]);
    assert_eq!(document("\"\u{e31}x"), ["x"]);
    assert_eq!(document("\"\u{e31}"), Vec::<String>::new());
    assert_eq!(document("don't 3.14 e.g."), ["don't", "3.14", "e.g"]);
}

#[test]
fn each_hangul_syllable_and_each_loose_jamo_is_a_unit_of_its_own() {
    let khieukh = "\u{110f}";
    assert_eq!(query("ㅋㅋㅋ"), [khieukh.repeat(2), khieukh.repeat(2)]);
    assert_eq!(query("ㅋ"), [khieukh]);
    assert_eq!(query("ㅠㅠ"), ["\u{1172}\u{1172}"]);
    assert_eq!(query("ㄱ가나"), ["\u{1100}가", "가나"]);
    assert_eq!(query("ﾡﾡ"), query("ㄱㄱ"));
    assert_eq!(
        document("ㄱㅅ"),
        ["\u{1100}\u{1109}", "\u{1100}", "\u{1109}"]
    );
}

#[test]
fn a_mark_or_joiner_after_hangul_stays_with_the_unit_before_it() {
    assert_eq!(document("가\u{301}"), ["가\u{301}"]);
    assert_eq!(
        document("한\u{200d}국"),
        ["한\u{200d}국", "한\u{200d}", "국"]
    );
    assert_eq!(
        positioned("한\u{200d}국 x", Purpose::Query),
        [("한\u{200d}국".to_owned(), 0), ("x".to_owned(), 2)]
    );
}

#[test]
fn latin_next_to_hangul_splits_into_a_word_and_a_run() {
    assert_eq!(query("RhizoDB에서"), ["rhizodb", "에서"]);
}

#[test]
fn every_query_term_of_a_text_is_a_document_term_of_it() {
    for text in [
        "서울에서 만나요",
        "東京都に行く",
        "Graph DATABASE",
        "a한b글",
        "ภาษาไทยง่ายมาก",
    ] {
        let stored = document(text);
        for term in query(text) {
            assert!(stored.contains(&term), "{term} missing from {stored:?}");
        }
    }
}

#[test]
fn control_characters_never_reach_a_term() {
    for text in ["x\u{0}\u{903}y", "a\u{0}\u{301}b", "x\u{7}\u{200d}y"] {
        let found = document(text);
        assert!(!found.is_empty(), "{text:?} gave no terms");
        for term in found {
            assert!(
                !term.chars().any(char::is_control),
                "{term:?} from {text:?}"
            );
        }
    }
}

#[test]
fn invisible_format_characters_inside_a_word_are_dropped() {
    for text in [
        "Ver\u{ad}sicherung",
        "Ver\u{2060}sicherung",
        "Ver\u{feff}sicherung",
        "Versi\u{200e}cherung",
    ] {
        assert_eq!(document(text), ["versicherung"], "{text:?}");
        assert_eq!(query(text), ["versicherung"], "{text:?}");
    }
    assert_eq!(query("東\u{2060}京"), query("東京"));
    assert_eq!(
        document("한\u{200d}국"),
        ["한\u{200d}국", "한\u{200d}", "국"]
    );
}

#[test]
fn a_double_quote_inside_a_hebrew_word_splits_it_as_a_query_does() {
    for text in ["צה\"ל", "ארה\"ב"] {
        let stored = document(text);
        let typed = clauses(text);
        assert!(!typed.is_empty(), "{text:?}");
        for clause in typed {
            let Clause::Term(term) = clause else {
                panic!("{text:?} gave {clause:?}");
            };
            assert!(stored.contains(&term), "{term:?} not in {stored:?}");
        }
    }
}

#[test]
fn composed_and_decomposed_text_give_the_same_terms() {
    assert_eq!(document("cafe\u{301} Åsa"), document("café A\u{30a}sa"));
    assert_eq!(document("cafe\u{301}"), ["café"]);
    assert_eq!(
        document("\u{1109}\u{1165}\u{110b}\u{116e}\u{11af}"),
        document("서울")
    );
}

#[test]
fn the_probe_holds_text_that_normalization_changes() {
    assert!(document(PROBE).contains(&"café".to_owned()));
    assert!(document(PROBE).contains(&"fi".to_owned()));
}

#[test]
fn compatibility_forms_fold_to_their_plain_letters() {
    assert_eq!(
        document("ﬁle ＲｈｉｚｏＤＢ ｶﾀｶﾅ"),
        document("file RhizoDB カタカナ")
    );
}

#[test]
fn a_word_takes_one_position_and_a_run_one_per_cluster() {
    assert_eq!(
        positioned("big 서울에 x", Purpose::Document),
        [
            ("big".to_owned(), 0),
            ("서울".to_owned(), 1),
            ("울에".to_owned(), 2),
            ("서".to_owned(), 1),
            ("울".to_owned(), 2),
            ("에".to_owned(), 3),
            ("x".to_owned(), 4),
        ]
    );
    assert_eq!(
        positioned("집 서울 x", Purpose::Query),
        [
            ("집".to_owned(), 0),
            ("서울".to_owned(), 1),
            ("x".to_owned(), 3),
        ]
    );
}

#[test]
fn quoted_text_is_a_phrase_and_other_terms_stand_alone() {
    assert_eq!(
        clauses("graph \"Store  of\" data graph"),
        [
            Clause::Term("data".to_owned()),
            Clause::Term("graph".to_owned()),
            Clause::Phrase(vec![term("store", 0), term("of", 1)]),
        ]
    );
}

#[test]
fn a_phrase_of_one_term_is_the_term_and_an_unclosed_quote_runs_to_the_end() {
    assert_eq!(
        clauses("\"graph\" \"\" \"!!\" \"open phrase"),
        [
            Clause::Term("graph".to_owned()),
            Clause::Phrase(vec![term("open", 0), term("phrase", 1)]),
        ]
    );
}

#[test]
fn a_phrase_keeps_the_positions_of_a_run() {
    assert_eq!(
        clauses("\"서울에서 만나\""),
        [Clause::Phrase(vec![
            term("서울", 0),
            term("울에", 1),
            term("에서", 2),
            term("만나", 4),
        ])]
    );
}

#[test]
fn a_star_right_after_a_word_makes_it_a_prefix() {
    assert_eq!(
        clauses("graph* data stor*e graph * Ｒｈｉｚｏ＊ \"in* phrase\" 東京*"),
        [
            Clause::Term("data".to_owned()),
            Clause::Term("e".to_owned()),
            Clause::Term("graph".to_owned()),
            Clause::Term("東京".to_owned()),
            Clause::Prefix("graph".to_owned()),
            Clause::Prefix("rhizo".to_owned()),
            Clause::Prefix("stor".to_owned()),
            Clause::Phrase(vec![term("in", 0), term("phrase", 1)]),
        ]
    );
    assert!(clauses("* **").is_empty());
}

const POOL: &[char] = &[
    'a',
    'b',
    'Z',
    'k',
    '0',
    '7',
    '9',
    'e',
    '\u{301}',
    '\u{e9}',
    '\u{c5}',
    '\u{30a}',
    '\u{130}',
    '\u{3a3}',
    '\u{ac00}',
    '\u{d55c}',
    '\u{ad6d}',
    '\u{3131}',
    '\u{314b}',
    '\u{314f}',
    '\u{1100}',
    '\u{1161}',
    '\u{11a8}',
    '\u{ffa1}',
    '\u{3042}',
    '\u{304b}',
    '\u{30ab}',
    '\u{ff76}',
    '\u{6771}',
    '\u{4eac}',
    '\u{2a6df}',
    '\u{e01}',
    '\u{e32}',
    '\u{e31}',
    '\u{e48}',
    '\u{e52}',
    '\u{e81}',
    '\u{1780}',
    '\u{1000}',
    '\u{103a}',
    '\u{915}',
    '\u{94d}',
    '\u{903}',
    '\u{200d}',
    '\u{200c}',
    '\u{fe0f}',
    '\u{fe00}',
    '\u{0}',
    '\u{7}',
    '\u{1f}',
    '\u{7f}',
    '\u{85}',
    '\u{feff}',
    '\u{200b}',
    ' ',
    ' ',
    '\t',
    '\n',
    '\r',
    '\u{a0}',
    '\u{3000}',
    '\u{2028}',
    '.',
    ',',
    '\'',
    '"',
    '*',
    '-',
    '_',
    '\u{5e6}',
    '\u{5d4}',
    '\u{5dc}',
    '\u{5b4}',
    '\u{ad}',
    '\u{2060}',
    '\u{e0041}',
    '\u{1f469}',
    '\u{1f4bb}',
    '\u{fb01}',
    '\u{ff21}',
    '\u{b2}',
];

fn mixed_text() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(POOL), 0..20)
        .prop_map(|characters| characters.into_iter().collect())
}

fn joins_the_character_before(character: char) -> bool {
    format!("a{character}").graphemes(true).count() == 1
}

const PURPOSES: [Purpose; 2] = [Purpose::Document, Purpose::Query];

proptest! {
    #![proptest_config(ProptestConfig::with_cases(5000))]

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn no_term_is_empty_holds_whitespace_or_a_control_character(text in mixed_text()) {
        for purpose in PURPOSES {
            for term in terms(&text, purpose) {
                prop_assert!(!term.text.is_empty(), "empty term from {text:?}");
                prop_assert!(
                    !term.text.chars().any(|character| character.is_whitespace() || character.is_control()),
                    "{:?} from {text:?}",
                    term.text
                );
            }
        }
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn no_term_starts_with_a_character_that_joins_the_one_before_it(text in mixed_text()) {
        for purpose in PURPOSES {
            for term in terms(&text, purpose) {
                let first = term.text.chars().next().unwrap();
                prop_assert!(
                    !joins_the_character_before(first),
                    "{:?} from {text:?}",
                    term.text
                );
            }
        }
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn positions_start_at_zero_and_never_go_back(text in mixed_text()) {
        let query = terms(&text, Purpose::Query);
        let document = terms(&text, Purpose::Document);
        for found in [&query, &document] {
            if let Some(first) = found.first() {
                prop_assert_eq!(first.position, 0, "{:?}", text);
            }
        }
        prop_assert!(
            query.windows(2).all(|pair| pair[0].position < pair[1].position),
            "{query:?} from {text:?}"
        );
        let mut distinct: Vec<u32> = document.iter().map(|term| term.position).collect();
        distinct.sort_unstable();
        distinct.dedup();
        prop_assert!(
            distinct.iter().copied().eq(0..u32::try_from(distinct.len()).unwrap()),
            "{document:?} from {text:?}"
        );
        for term in &query {
            prop_assert!(
                distinct.binary_search(&term.position).is_ok(),
                "{term:?} from {text:?}"
            );
        }
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn a_space_between_two_texts_gives_the_terms_of_each_in_turn(
        left in mixed_text(),
        right in mixed_text(),
    ) {
        let joined = format!("{left} {right}");
        for purpose in PURPOSES {
            let before = terms(&left, purpose);
            let after = terms(&right, purpose);
            let both = terms(&joined, purpose);
            prop_assert_eq!(both.len(), before.len() + after.len(), "{:?}", joined);
            let (head, tail) = both.split_at(before.len());
            prop_assert_eq!(head, before.as_slice(), "{:?}", joined);
            if let (Some(own), Some(shifted)) = (after.first(), tail.first()) {
                let ceiling = before.last().map_or(0, |last| last.position);
                prop_assert!(
                    before.is_empty() || shifted.position > ceiling,
                    "{:?}",
                    joined
                );
                for (alone, together) in after.iter().zip(tail) {
                    prop_assert_eq!(&alone.text, &together.text, "{:?}", joined);
                    prop_assert_eq!(
                        alone.position - own.position,
                        together.position - shifted.position,
                        "{:?}",
                        joined
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn typing_the_stored_text_as_a_query_looks_only_for_what_it_stored(text in mixed_text()) {
        let stored: Vec<String> = terms(&text, Purpose::Document)
            .into_iter()
            .map(|term| term.text)
            .collect();
        for clause in clauses(&text) {
            let looked_for = match &clause {
                Clause::Term(term) | Clause::Prefix(term) => vec![term.clone()],
                Clause::Phrase(terms) => terms.iter().map(|term| term.text.clone()).collect(),
            };
            for term in looked_for {
                prop_assert!(
                    stored.contains(&term),
                    "{text:?} as a query gives {clause:?}, but stored {stored:?}"
                );
            }
        }
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn typing_a_stored_term_finds_a_term_the_text_stored(text in mixed_text()) {
        let stored: Vec<String> = terms(&text, Purpose::Document)
            .into_iter()
            .map(|term| term.text)
            .collect();
        for term in &stored {
            let typed = terms(term, Purpose::Query);
            prop_assert!(!typed.is_empty(), "{term:?} from {text:?} gives no query terms");
            for found in typed {
                prop_assert!(
                    stored.contains(&found.text),
                    "{term:?} typed gives {:?}, which {text:?} did not store",
                    found.text
                );
            }
        }
    }
}

const ASCII_POOL: &[char] = &[
    'a', 'B', 'z', '0', '9', '_', '\'', '.', ',', ':', ';', '-', '*', '"', ' ', '\t', '\r', '\n',
    '\u{b}', '\u{c}', '\u{0}', '\u{7}', '\u{1f}', '\u{7f}', '!', '@', '/', '$', '%', '\u{301}',
    '\u{ac00}', '\u{d55c}', '\u{e9}', '\u{fb01}', '\u{e31}', '\u{200d}',
];

fn ascii_heavy_text() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(ASCII_POOL), 0..40)
        .prop_map(|characters| characters.into_iter().collect())
}

fn every_segment_through_unicode(text: &str, purpose: Purpose) -> (Vec<Term>, Vec<usize>) {
    let normalized: String = text.nfkc().collect();
    let mut terms = Vec::new();
    let starred = scan_by(&normalized, purpose, |_| false, collect_into(&mut terms));
    (terms, starred)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(20000))]

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn ascii_segments_give_the_terms_the_unicode_steps_give(text in ascii_heavy_text()) {
        for purpose in PURPOSES {
            let mut terms = Vec::new();
            let starred = scan(&nfkc(&text), purpose, collect_into(&mut terms));
            prop_assert_eq!(
                (terms, starred),
                every_segment_through_unicode(&text, purpose),
                "{:?}",
                text
            );
        }
    }
}

#[test]
fn another_unicode_version_of_any_table_gives_another_fingerprint() {
    let current = unicode_versions();
    assert_eq!(fingerprint(), fingerprint_of(&current).as_slice());
    for table in 0..current.len() {
        let mut older = current;
        older[table].1 = older[table].1.wrapping_sub(1);
        assert_ne!(fingerprint_of(&older), fingerprint(), "table {table}");
    }
}

#[test]
fn the_fingerprint_is_computed_once_per_process() {
    assert!(std::ptr::eq(fingerprint(), fingerprint()));
}

type Pinned = &'static [(&'static str, u32)];

#[test]
fn tricky_text_gives_the_terms_it_always_gave() {
    let cases: &[(&str, Pinned, Pinned)] = &[
        ("", &[], &[]),
        (" \t\n ", &[], &[]),
        ("!!!...---,,,", &[], &[]),
        (
            "---a...b!!!c???",
            &[("a", 0), ("b", 1), ("c", 2)],
            &[("a", 0), ("b", 1), ("c", 2)],
        ),
        (
            "Hello, World!!! foo--bar...baz",
            &[
                ("hello", 0),
                ("world", 1),
                ("foo", 2),
                ("bar", 3),
                ("baz", 4),
            ],
            &[
                ("hello", 0),
                ("world", 1),
                ("foo", 2),
                ("bar", 3),
                ("baz", 4),
            ],
        ),
        (
            "STRAßE Straße strasse",
            &[("straße", 0), ("straße", 1), ("strasse", 2)],
            &[("straße", 0), ("straße", 1), ("strasse", 2)],
        ),
        (
            "ΟΔΟΣ ΣΑΣ Σ ΣΑ",
            &[("οδος", 0), ("σας", 1), ("σ", 2), ("σα", 3)],
            &[("οδος", 0), ("σας", 1), ("σ", 2), ("σα", 3)],
        ),
        (
            "İstanbul ISTANBUL",
            &[("i\u{307}stanbul", 0), ("istanbul", 1)],
            &[("i\u{307}stanbul", 0), ("istanbul", 1)],
        ),
        (
            "ǄEMAL ǅemal ǆemal",
            &[("džemal", 0), ("džemal", 1), ("džemal", 2)],
            &[("džemal", 0), ("džemal", 1), ("džemal", 2)],
        ),
        (
            "ﬁne Ｘ² ① ㎏",
            &[("fine", 0), ("x2", 1), ("1", 2), ("kg", 3)],
            &[("fine", 0), ("x2", 1), ("1", 2), ("kg", 3)],
        ),
        (
            "Cafe\u{301} café CAFÉ",
            &[("café", 0), ("café", 1), ("café", 2)],
            &[("café", 0), ("café", 1), ("café", 2)],
        ),
        (
            "e-mail_me don't 3.14 x.y",
            &[
                ("e", 0),
                ("mail_me", 1),
                ("don't", 2),
                ("3.14", 3),
                ("x.y", 4),
            ],
            &[
                ("e", 0),
                ("mail_me", 1),
                ("don't", 2),
                ("3.14", 3),
                ("x.y", 4),
            ],
        ),
        (
            "서울에서 만나요",
            &[
                ("서울", 0),
                ("울에", 1),
                ("에서", 2),
                ("서", 0),
                ("울", 1),
                ("에", 2),
                ("서", 3),
                ("만나", 4),
                ("나요", 5),
                ("만", 4),
                ("나", 5),
                ("요", 6),
            ],
            &[
                ("서울", 0),
                ("울에", 1),
                ("에서", 2),
                ("만나", 4),
                ("나요", 5),
            ],
        ),
        (
            "東京都に行く カタカナ",
            &[
                ("東京", 0),
                ("京都", 1),
                ("都に", 2),
                ("に行", 3),
                ("行く", 4),
                ("東", 0),
                ("京", 1),
                ("都", 2),
                ("に", 3),
                ("行", 4),
                ("く", 5),
                ("カタ", 6),
                ("タカ", 7),
                ("カナ", 8),
                ("カ", 6),
                ("タ", 7),
                ("カ", 8),
                ("ナ", 9),
            ],
            &[
                ("東京", 0),
                ("京都", 1),
                ("都に", 2),
                ("に行", 3),
                ("行く", 4),
                ("カタ", 6),
                ("タカ", 7),
                ("カナ", 8),
            ],
        ),
        (
            "ภาษาไทย",
            &[
                ("ภา", 0),
                ("าษ", 1),
                ("ษา", 2),
                ("าไ", 3),
                ("ไท", 4),
                ("ทย", 5),
                ("ภ", 0),
                ("า", 1),
                ("ษ", 2),
                ("า", 3),
                ("ไ", 4),
                ("ท", 5),
                ("ย", 6),
            ],
            &[
                ("ภา", 0),
                ("าษ", 1),
                ("ษา", 2),
                ("าไ", 3),
                ("ไท", 4),
                ("ทย", 5),
            ],
        ),
        (
            "ㅋㅋㅋ 가 ㄱ가나",
            &[
                ("ᄏᄏ", 0),
                ("ᄏᄏ", 1),
                ("ᄏ", 0),
                ("ᄏ", 1),
                ("ᄏ", 2),
                ("가", 3),
                ("ᄀ가", 4),
                ("가나", 5),
                ("ᄀ", 4),
                ("가", 5),
                ("나", 6),
            ],
            &[
                ("ᄏᄏ", 0),
                ("ᄏᄏ", 1),
                ("가", 3),
                ("ᄀ가", 4),
                ("가나", 5),
            ],
        ),
        (
            "graph* 그래프* \"two words\"",
            &[
                ("graph", 0),
                ("그래", 1),
                ("래프", 2),
                ("그", 1),
                ("래", 2),
                ("프", 3),
                ("two", 4),
                ("words", 5),
            ],
            &[
                ("graph", 0),
                ("그래", 1),
                ("래프", 2),
                ("two", 4),
                ("words", 5),
            ],
        ),
        (
            "a\0b\u{7}c",
            &[("a", 0), ("b", 1), ("c", 2)],
            &[("a", 0), ("b", 1), ("c", 2)],
        ),
        (
            "Ver\u{ad}si\u{2060}cherung",
            &[("versicherung", 0)],
            &[("versicherung", 0)],
        ),
        (
            "abcGRAPH그래프data",
            &[
                ("abcgraph", 0),
                ("그래", 1),
                ("래프", 2),
                ("그", 1),
                ("래", 2),
                ("프", 3),
                ("data", 4),
            ],
            &[("abcgraph", 0), ("그래", 1), ("래프", 2), ("data", 4)],
        ),
    ];
    for (text, document, query) in cases {
        for (purpose, expected) in [(Purpose::Document, document), (Purpose::Query, query)] {
            let expected: Vec<(String, u32)> = expected
                .iter()
                .map(|(term, position)| ((*term).to_owned(), *position))
                .collect();
            assert_eq!(positioned(text, purpose), expected, "{text:?} {purpose:?}");
        }
    }
}

#[test]
fn a_very_long_word_is_one_term() {
    for (text, term) in [
        ("A".repeat(100_000), "a".repeat(100_000)),
        ("Ä".repeat(50_000), "ä".repeat(50_000)),
        ("ΣΑ".repeat(20_000), "σα".repeat(20_000)),
        (format!("--{}--", "x".repeat(70_000)), "x".repeat(70_000)),
    ] {
        for purpose in PURPOSES {
            assert_eq!(
                positioned(&text, purpose),
                [(term.clone(), 0)],
                "{purpose:?}"
            );
        }
    }
    let run = "가나".repeat(10_000);
    let document = terms(&run, Purpose::Document);
    assert_eq!(document.len(), 19_999 + 20_000);
    assert_eq!(document.last(), Some(&term("나", 19_999)));
    let query = terms(&run, Purpose::Query);
    assert_eq!(query.len(), 19_999);
    assert!(
        query
            .iter()
            .all(|term| term.text == "가나" || term.text == "나가")
    );
}
