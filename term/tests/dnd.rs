use base64::engine::general_purpose::STANDARD_NO_PAD;
use base64::Engine;
use proptest::prelude::*;
use sha2::{Digest, Sha256};
use wezterm_escape_parser::dnd::KittyDnd;
use wezterm_escape_parser::osc::OperatingSystemCommand;
use wezterm_escape_parser::parser::Parser;
use wezterm_escape_parser::Action;
use wezterm_term::dnd::*;

fn unescape(s: &str) -> Vec<u8> {
    let (b, mut out, mut i) = (s.as_bytes(), vec![], 0);
    while i < b.len() {
        match b[i] {
            b'\\' => {
                i += 1;
                match b[i] {
                    b'e' => out.push(0x1b),
                    b'x' => {
                        out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
                        i += 2;
                    }
                    c => out.push(c),
                }
            }
            b'{' => {
                let end = i + s[i..].find('}').unwrap();
                let (n, c) = s[i + 1..end].split_once('*').unwrap();
                out.extend(std::iter::repeat(c.as_bytes()[0]).take(n.parse().unwrap()));
                i = end;
            }
            c => out.push(c),
        }
        i += 1;
    }
    out
}

fn osc(reply: &KittyDnd) -> String {
    OperatingSystemCommand::KittyDnd(reply.clone()).to_string()
}

fn head(line: &str) -> &str {
    &line[..line
        .match_indices(';')
        .nth(1)
        .map_or(40, |(i, _)| i + 17)
        .min(line.len())]
}

fn short(line: &str) -> String {
    format!(
        "{}... [{} chars, sha256 {:x}]",
        head(line),
        line.len(),
        Sha256::digest(line)
    )
}

fn render(out: &[DndOutput]) -> Vec<String> {
    let lines: Vec<(String, String)> = out
        .iter()
        .map(|o| match o {
            DndOutput::Reply(r) => {
                let text = osc(r).replace('\\', "\\\\").replace('\x1b', "\\e");
                (
                    text.splitn(3, ';').nth(1).unwrap().to_string(),
                    format!("reply {text}"),
                )
            }
            DndOutput::Alert(a) => (String::new(), format!("alert {a:?}")),
        })
        .collect();
    let (mut res, mut i) = (vec![], 0);
    while i < lines.len() {
        let same = |l: &&(String, String)| !l.0.is_empty() && l.0 == lines[i].0;
        let run = lines[i..].iter().take_while(same).count();
        let shown = if run < 3 { 1 } else { run };
        let all: Vec<&str> = lines[i..i + shown].iter().map(|l| l.1.as_str()).collect();
        let (first, joined) = (all[0], all.join("\n"));
        res.push(match (run < 3, first.chars().count() > 100) {
            (true, false) => first.to_string(),
            (true, true) => short(first),
            _ => format!(
                "{}... x{run} [sha256 {:x}]",
                head(first),
                Sha256::digest(joined)
            ),
        });
        i += shown;
    }
    res
}

fn event(w: &[&str]) -> DndHostEvent {
    let n = |i: usize| w[i].parse::<i32>().unwrap();
    let pointer = || {
        let allowed = DndOperations {
            copy: w[5].contains("copy"),
            mov: w[5].contains("move"),
        };
        (
            n(1),
            n(2),
            n(3),
            n(4),
            allowed,
            w[6..].iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        )
    };
    match w[0] {
        "leave" => DndHostEvent::Leave,
        "motion" => {
            let (x, y, px, py, allowed, mimes) = pointer();
            DndHostEvent::Motion {
                x,
                y,
                px,
                py,
                allowed,
                mimes,
            }
        }
        "drop" => {
            let (x, y, px, py, allowed, mimes) = pointer();
            DndHostEvent::Drop {
                x,
                y,
                px,
                py,
                allowed,
                mimes,
            }
        }
        "data" => {
            let result = match w[2] {
                "text" => Ok(w[3..].join(" ").into_bytes()),
                "pattern" => Ok((0..n(3) as usize).map(|i| (i % 251) as u8).collect()),
                _ => Err(match w[3] {
                    "NotFound" => DndError::NotFound,
                    "PermissionDenied" => DndError::PermissionDenied,
                    "Io" => DndError::Io,
                    "TooBig" => DndError::TooBig,
                    _ => DndError::Invalid,
                }),
            };
            DndHostEvent::Data {
                serial: n(1) as u32,
                result,
            }
        }
        other => panic!("unknown scenario line {}", other),
    }
}

fn feed(state: &mut DndState, parser: &mut Parser, bytes: &[u8], out: &mut Vec<DndOutput>) -> bool {
    let mut seen = false;
    for action in parser.parse_as_vec(bytes) {
        if let Action::OperatingSystemCommand(command) = action {
            if let OperatingSystemCommand::KittyDnd(cmd) = *command {
                seen = true;
                state.client_command(cmd, out);
            }
        }
    }
    seen
}

fn check_data(sent: &[u8], out: &[DndOutput]) {
    let replies: Vec<&KittyDnd> = out
        .iter()
        .filter_map(|o| match o {
            DndOutput::Reply(r) => Some(r),
            _ => None,
        })
        .collect();
    if replies.iter().any(|r| r.kind == Some('R')) {
        return;
    }
    let last = replies
        .last()
        .expect("a served request ends with an end marker");
    assert!(last.payload.is_empty() && !last.more, "missing end marker");
    let joined: Vec<u8> = replies.iter().flat_map(|r| r.payload.clone()).collect();
    assert_eq!(
        STANDARD_NO_PAD.decode(joined).unwrap(),
        sent,
        "data corrupted"
    );
}

fn transcript(script: &str) -> String {
    let mut state = DndState::new(Some("1:local".to_string()));
    let mut parser = Parser::new();
    let mut log = String::new();
    for line in script.lines().filter(|l| !l.trim().is_empty()) {
        log += &format!("{line}\n");
        let (mut out, mut verdict, mut note) = (vec![], None, false);
        let words: Vec<&str> = line.split(' ').collect();
        match words[0] {
            w if w.starts_with('#') => continue,
            "machine" => {
                state = DndState::new((words[1] != "unknown").then(|| words[1].to_string()))
            }
            "reset" => state.reset(&mut out),
            "repeat" | ">" => {
                let times = if words[0] == ">" {
                    1
                } else {
                    words[1].parse().unwrap()
                };
                let bytes = unescape(&line[line.find('>').unwrap() + 2..]);
                for _ in 0..times {
                    note |= !feed(&mut state, &mut parser, &bytes, &mut out);
                }
            }
            _ => {
                let expanded = String::from_utf8(unescape(line)).unwrap();
                let event = event(&expanded.split(' ').collect::<Vec<_>>());
                let sent = match &event {
                    DndHostEvent::Data {
                        result: Ok(bytes), ..
                    } => Some(bytes.clone()),
                    _ => None,
                };
                let consumed = state.host_event(event, &mut out);
                if let (true, Some(sent)) = (consumed, sent) {
                    check_data(&sent, &out);
                }
                verdict = Some(consumed);
            }
        }
        for l in render(&out) {
            log += &format!("  {l}\n");
        }
        if note {
            log += "  (not an OSC 72 command)\n";
        }
        if let Some(v) = verdict {
            log += &format!("  -> {v}\n");
        }
    }
    log
}

#[test]
fn transcripts() {
    insta::glob!("dnd/*.txt", |path| {
        insta::assert_snapshot!(transcript(&std::fs::read_to_string(path).unwrap()));
    });
}

#[derive(Debug, Clone)]
enum Step {
    Client(String),
    Host(DndHostEvent),
}

fn client(messages: Vec<&'static str>) -> impl Strategy<Value = Step> {
    prop::sample::select(messages).prop_map(|m| Step::Client(format!("\x1b]72;{m}\x1b\\")))
}

fn pointer(drop: bool) -> impl Strategy<Value = Step> {
    let mimes = prop::sample::subsequence(vec!["text/plain", "text/uri-list", "image/png"], 1..=3)
        .prop_map(|m| m.into_iter().map(String::from).collect::<Vec<_>>());
    (0..40i32, 0..20i32, 0..400i32, 0..400i32, 1..4u8, mimes).prop_map(
        move |(x, y, px, py, ops, mimes)| {
            let allowed = DndOperations {
                copy: ops & 1 != 0,
                mov: ops & 2 != 0,
            };
            Step::Host(if drop {
                DndHostEvent::Drop {
                    x,
                    y,
                    px,
                    py,
                    allowed,
                    mimes,
                }
            } else {
                DndHostEvent::Motion {
                    x,
                    y,
                    px,
                    py,
                    allowed,
                    mimes,
                }
            })
        },
    )
}

fn answer() -> impl Strategy<Value = Step> {
    let result = prop_oneof![
        3 => prop::collection::vec(any::<u8>(), 0..5000).prop_map(Ok),
        1 => Just(Err(DndError::Io)),
    ];
    (0..2u32, result).prop_map(|(serial, result)| Step::Host(DndHostEvent::Data { serial, result }))
}

fn noise() -> impl Strategy<Value = Step> {
    let grammar = (
        prop::sample::select(vec!["a", "a", "m", "m", "m", "r", "r", "r", "q", "A", "z"]),
        prop::sample::select(vec![0, 0, 0, 0, 1, 2, -1]),
        prop::sample::select(vec![1, 1, 2, 0, 3]),
        prop::sample::select(vec![
            "",
            "",
            "text/plain",
            "text/plain text/uri-list",
            "1:other",
            ";;",
        ]),
        prop::sample::select(vec![0, 0, 0, 0, 0, 0, 0, 0, 1]),
    )
        .prop_map(|(t, x, o, payload, m)| {
            Step::Client(format!("\x1b]72;t={t}:m={m}:x={x}:o={o};{payload}\x1b\\"))
        });
    prop_oneof![3 => grammar, 1 => pointer(false), 1 => pointer(true), 1 => answer(), 1 => Just(Step::Host(DndHostEvent::Leave))]
}

fn episode() -> impl Strategy<Value = Vec<Step>> {
    let maybe = |s: BoxedStrategy<Step>| prop::option::weighted(0.85, s);
    (
        maybe(pointer(false).boxed()),
        maybe(
            client(vec![
                "t=m:o=1",
                "t=m:o=2;text/plain",
                "t=m:o=1;image/png text/plain",
            ])
            .boxed(),
        ),
        maybe(pointer(true).boxed()),
        maybe(client(vec!["t=r:x=1", "t=r:x=2", "t=r:x=9", "t=r:y=1"]).boxed()),
        maybe(answer().boxed()),
        maybe(client(vec!["t=r:o=1", "t=r", "t=A", "t=a"]).boxed()),
    )
        .prop_map(|(a, b, c, d, e, f)| vec![a, b, c, d, e, f].into_iter().flatten().collect())
}

fn session() -> impl Strategy<Value = Vec<Step>> {
    let part = prop_oneof![4 => episode(), 1 => prop::collection::vec(noise(), 1..4)];
    prop::collection::vec(part, 1..8).prop_map(|parts| parts.concat())
}

fn run_steps(steps: Vec<Step>) {
    let mut state = DndState::new(Some("1:local".to_string()));
    let mut parser = Parser::new();
    let (mut open, mut last) = (false, None::<u32>);
    feed(&mut state, &mut parser, b"\x1b]72;t=a\x1b\\", &mut vec![]);
    for step in steps {
        let mut out = vec![];
        let size = match step {
            Step::Client(bytes) => {
                feed(&mut state, &mut parser, bytes.as_bytes(), &mut out);
                bytes.len()
            }
            Step::Host(mut event) => {
                let size = match &mut event {
                    DndHostEvent::Data { serial, result } => {
                        *serial += last.unwrap_or(0);
                        result.as_ref().map_or(0, Vec::len)
                    }
                    DndHostEvent::Motion { mimes, .. } | DndHostEvent::Drop { mimes, .. } => {
                        mimes.iter().map(String::len).sum()
                    }
                    DndHostEvent::Leave => 0,
                };
                state.host_event(event, &mut out);
                size
            }
        };
        let mut replied = 0;
        for output in &out {
            match output {
                DndOutput::Reply(r) => {
                    replied += osc(r).len();
                    match r.kind {
                        Some('M') => open = true,
                        Some('m') => open = false,
                        Some('r') => assert!(open, "data reply without an open drop"),
                        _ => {}
                    }
                }
                DndOutput::Alert(DndAlert::ReadData { serial, .. }) => {
                    assert!(open, "read request without an open drop");
                    assert!(last.map_or(true, |l| *serial > l), "serial went backwards");
                    last = Some(*serial);
                }
                DndOutput::Alert(DndAlert::Finish { .. }) => open = false,
                DndOutput::Alert(_) => {}
            }
        }
        assert!(
            replied <= 4096 + 2 * size,
            "{} reply bytes for {} input bytes",
            replied,
            size
        );
    }
}

proptest! {
    #[test]
    fn random_sessions_hold_invariants(steps in session()) {
        run_steps(steps);
    }
}
