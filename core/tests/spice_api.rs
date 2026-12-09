use open_eda_file_tools_core::spice::{Dialect, parse_text};

#[test]
fn parses_title_subckt_instances_and_nested_directives() {
    let text = "RC lowpass\n\
        .subckt inv a y vdd vss w=1u\n\
        M1 y a vss vss nch w=1u\n\
        .model nch nmos level=1\n\
        .ends\n\
        X1 in out vdd vss inv\n\
        .end\n";
    let file = parse_text(text, None).unwrap();
    assert_eq!(file.title.as_deref(), Some("RC lowpass"));
    assert_eq!(file.dialect, Dialect::Hspice);
    assert_eq!(file.subckts.len(), 1);
    let sub = &file.subckts[0];
    assert_eq!(sub.name, "inv");
    assert_eq!(sub.ports, ["a", "y", "vdd", "vss"]);
    assert_eq!(sub.params[0].name, "w");
    assert_eq!(sub.params[0].value, "1u");
    assert_eq!(sub.instances.len(), 1);
    assert_eq!(sub.instances[0].positional, ["y", "a", "vss", "vss", "nch"]);
    assert_eq!(sub.instances[0].nodes, ["y", "a", "vss", "vss"]);
    assert_eq!(sub.instances[0].params[0].name, "w");
    assert_eq!(sub.instances[0].params[0].value, "1u");
    assert_eq!(sub.instances[0].model_or_value.as_deref(), Some("nch"));
    assert_eq!(sub.directives.len(), 1);
    assert_eq!(sub.directives[0].name, "model");
    assert_eq!(file.instances.len(), 1);
    assert_eq!(file.instances[0].name, "X1");
    assert_eq!(file.instances[0].model_or_value.as_deref(), Some("inv"));
    assert!(
        file.directives
            .iter()
            .any(|directive| directive.name == "end")
    );
}

#[test]
fn skips_control_and_protected_blocks_and_stops_at_end() {
    let text = "* deck\n\
        .control\nrun\n.endc\n\
        .protect\nRsecret a b 1k\n.unprotect\n\
        R1 a b 1k\n.end\nR2 c d 2k\n";
    let file = parse_text(text, None).unwrap();
    assert!(file.title.is_none());
    assert_eq!(file.instances.len(), 1);
    assert_eq!(file.instances[0].name, "R1");
    let names: Vec<_> = file.directives.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, ["control", "endc", "protect", "unprotect", "end"]);
}

#[test]
fn keeps_mismatched_ends_name() {
    let file = parse_text(".subckt inv a y\n.ends foo\n", None).unwrap();
    assert_eq!(file.subckts[0].ends_name.as_deref(), Some("foo"));
}

#[test]
fn title_continuation_stays_with_the_title() {
    let file = parse_text("RC low\n+ pass\n.subckt inv a y\n.ends\n", None).unwrap();
    assert_eq!(file.title.as_deref(), Some("RC low pass"));
}

#[test]
fn keeps_full_positional_tokens_for_a_five_terminal_mos() {
    let file = parse_text(".subckt x d g s b t\nM1 d g s b t nch w=1u\n.ends\n", None).unwrap();
    let device = &file.subckts[0].instances[0];
    assert_eq!(device.positional, ["d", "g", "s", "b", "t", "nch"]);
    assert_eq!(device.nodes, ["d", "g", "s", "b"]);
    assert_eq!(device.model_or_value.as_deref(), Some("t"));
}
