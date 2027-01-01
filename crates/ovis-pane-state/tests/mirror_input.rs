use ovis_pane_state::mirror_input::mirror_input;

fn agent() -> Result<Option<String>, &'static str> {
    Ok(Some("gjc".to_string()))
}

fn no_agent() -> Result<Option<String>, &'static str> {
    Ok(None)
}

fn unreachable() -> Result<Option<String>, &'static str> {
    Err("herdr did not answer")
}

#[test]
// Original: "a pasted block of lines reaches an agent on a mirrored pane as one bracketed paste"
fn pasted_block_of_lines_reaches_agent_as_one_bracketed_paste() {
    assert_eq!(
        mirror_input("line one\rline two", agent),
        "\x1b[200~line one\rline two\x1b[201~"
    );
    assert_eq!(
        mirror_input("line one\r\rline three\r", agent),
        "\x1b[200~line one\r\rline three\r\x1b[201~"
    );
    assert_eq!(
        mirror_input("line one\nline two", agent),
        "\x1b[200~line one\nline two\x1b[201~"
    );
}

#[test]
// Original: "a pane without an agent gets a pasted block exactly as it came"
fn pane_without_agent_gets_pasted_block_as_it_came() {
    assert_eq!(
        mirror_input("line one\rline two", no_agent),
        "line one\rline two"
    );
}

#[test]
// Original: "a pasted block goes as it came when herdr cannot say what the pane runs"
fn pasted_block_goes_as_it_came_when_herdr_cannot_say() {
    assert_eq!(
        mirror_input("line one\rline two", unreachable),
        "line one\rline two"
    );
}

#[test]
// Original: "keys and a line that ends in Enter go as they were typed, and herdr is not asked about them"
fn keys_and_line_ending_in_enter_go_as_typed_and_herdr_not_asked() {
    let mut asked = 0usize;
    for typed in [
        "a", "한", "\r", "\x03", "\x1b", "\t", "\x1b[A", "\x1bOA", "echo a\r", "\r\r",
    ] {
        let out = mirror_input(typed, || -> Result<Option<String>, ()> {
            asked += 1;
            Ok(Some("gjc".to_string()))
        });
        assert_eq!(out, typed);
    }
    assert_eq!(asked, 0);
}

#[test]
// Original: "a pasted block that holds an escape byte, as coloured output does, is still one paste"
fn pasted_block_holding_escape_byte_is_still_one_paste() {
    assert_eq!(
        mirror_input("\x1b[31mline one\x1b[0m\rline two", agent),
        "\x1b[200~\x1b[31mline one\x1b[0m\rline two\x1b[201~"
    );
}

#[test]
// Original: "a paste the terminal already bracketed is not wrapped again"
fn paste_already_bracketed_is_not_wrapped_again() {
    let pasted = "\x1b[200~line one\rline two\x1b[201~";
    assert_eq!(mirror_input(pasted, agent), pasted);
}

#[test]
// Original: "a composer's canonical submit keeps its one pair, and its bare lines get exactly one for an agent"
fn composers_canonical_submit_keeps_one_pair_and_bare_lines_get_one_for_agent() {
    let wrapped = "\x1b[200~첫 줄\tcolumn\rsecond ✓\x1b[201~";
    assert_eq!(mirror_input(wrapped, agent), wrapped);
    assert_eq!(mirror_input(wrapped, no_agent), wrapped);
    assert_eq!(mirror_input("첫 줄\tcolumn\rsecond ✓", agent), wrapped);
    assert_eq!(
        mirror_input("첫 줄\tcolumn\rsecond ✓", no_agent),
        "첫 줄\tcolumn\rsecond ✓"
    );
}

#[test]
// Original: "raw terminal input is not validated here: a marker inside it goes as typed, as before"
fn raw_terminal_input_not_validated_marker_inside_goes_as_typed() {
    let raw = "line one\x1b[201~\rline two";
    assert_eq!(mirror_input(raw, agent), raw);
    assert_eq!(mirror_input("\x1b[201~", agent), "\x1b[201~");
}
