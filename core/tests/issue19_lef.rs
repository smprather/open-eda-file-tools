use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use open_eda_file_tools_core::lef::{LefParseOptions, parse_lef_with_options};

struct Scratch(PathBuf);

impl Scratch {
    fn new(input: &str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "open_eda_issue19_lef_{}_{}.lef",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::write(&path, input).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn generated_rule_preserves_cut_spacing_with_trailing_qualifiers() {
    for qualifier in ["CENTERTOCENTER", "ADJACENTCUTS 3 WITHIN .5"] {
        let tech = Scratch::new(&format!(
            "VIARULE R GENERATE
              LAYER M1 ;
              LAYER M2 ;
              LAYER C1 ;
                SPACING .2 BY .3 {qualifier} ;
                RECT -.05 -.1 .05 .1 ;
            END R"
        ));
        let library =
            parse_lef_with_options(std::slice::from_ref(&tech.0), &LefParseOptions::default())
                .unwrap();
        let rule = library.via_rule("R").unwrap();
        assert_eq!(rule.cut_layer, "C1");
        assert_eq!(rule.cut_spacing, Some([0.2, 0.3]));
        assert_eq!(rule.cut_rect, Some([-0.05, -0.1, 0.05, 0.1]));
    }
}

#[test]
fn generated_rule_preserves_enclosures_with_trailing_qualifiers() {
    let tech = Scratch::new(
        "VIARULE R GENERATE
          LAYER M1 ;
            ENCLOSURE .02 .04 WIDTH .25 EXCEPTEXTRACUT .05 ;
          LAYER M2 ;
            ENCLOSURE .03 .06 WIDTH .5 ;
          LAYER C1 ;
            SPACING .2 BY .3 ;
        END R",
    );
    let library =
        parse_lef_with_options(std::slice::from_ref(&tech.0), &LefParseOptions::default()).unwrap();
    assert_eq!(
        library.via_rule("R").unwrap().enclosure,
        Some([0.02, 0.04, 0.03, 0.06]),
    );
}

#[test]
fn generated_rule_still_requires_operands_and_statement_terminators() {
    for statement in [
        "SPACING .2 .3 CENTERTOCENTER ;",
        "SPACING .2 BY CENTERTOCENTER ;",
        "ENCLOSURE .02 WIDTH .25 ;",
        "SPACING .2 BY .3 CENTERTOCENTER",
        "ENCLOSURE .02 .04 WIDTH .25",
    ] {
        let tech = Scratch::new(&format!(
            "VIARULE R GENERATE
              LAYER M1 ;
              LAYER M2 ;
              LAYER C1 ;
                {statement}
                RECT -.05 -.1 .05 .1 ;
            END R"
        ));
        let result =
            parse_lef_with_options(std::slice::from_ref(&tech.0), &LefParseOptions::default());
        assert!(result.is_err(), "accepted malformed statement {statement}");
    }
}
