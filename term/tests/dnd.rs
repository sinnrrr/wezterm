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
    let mut bytes = s.bytes();
    let mut out = vec![];
    while let Some(b) = bytes.next() {
        match b {
            b'\\' => match bytes.next().unwrap() {
                b'e' => out.push(0x1b),
                b'x' => {
                    let digits: String = bytes.by_ref().take(2).map(char::from).collect();
                    out.push(u8::from_str_radix(&digits, 16).unwrap());
                }
                c => out.push(c),
            },
            b'{' => {
                let spec: String = bytes
                    .by_ref()
                    .take_while(|&c| c != b'}')
                    .map(char::from)
                    .collect();
                let (count, text) = spec.split_once('*').unwrap();
                out.extend(text.repeat(count.parse().unwrap()).bytes());
            }
            c => out.push(c),
        }
    }
    out
}

fn osc(reply: &KittyDnd) -> String {
    OperatingSystemCommand::KittyDnd(reply.clone()).to_string()
}

fn host_event(line: &str) -> DndHostEvent {
    let words: Vec<&str> = line.split(' ').collect();
    let num = |i: usize| words[i].parse::<i32>().unwrap();
    match words[0] {
        "leave" => DndHostEvent::Leave,
        "motion" | "drop" => {
            let allowed = DndOperations {
                copy: words[5].contains("copy"),
                mov: words[5].contains("move"),
            };
            let mimes = words[6..].iter().map(|m| m.to_string()).collect();
            let (x, y, px, py) = (num(1), num(2), num(3), num(4));
            if words[0] == "drop" {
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
            }
        }
        "data" => DndHostEvent::Data {
            serial: num(1) as u32,
            result: match words[2] {
                "text" => Ok(words[3..].join(" ").into_bytes()),
                "pattern" => Ok((0..num(3) as usize).map(|i| (i % 251) as u8).collect()),
                "error" => Err(*[
                    DndError::NotFound,
                    DndError::PermissionDenied,
                    DndError::Io,
                    DndError::TooBig,
                    DndError::Invalid,
                ]
                .iter()
                .find(|e| format!("{:?}", e) == words[3])
                .unwrap()),
                other => panic!("unknown data kind {}", other),
            },
        },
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

fn replies(out: &[DndOutput]) -> Vec<&KittyDnd> {
    out.iter()
        .filter_map(|o| match o {
            DndOutput::Reply(r) => Some(r),
            DndOutput::Alert(_) => None,
        })
        .collect()
}

fn check_data(event: &DndHostEvent, out: &[DndOutput]) {
    let DndHostEvent::Data {
        result: Ok(sent), ..
    } = event
    else {
        return;
    };
    let replies = replies(out);
    if replies.iter().any(|r| r.kind == Some('R')) {
        return;
    }
    let last = replies
        .last()
        .expect("a served request ends with an end marker");
    assert!(last.payload.is_empty() && !last.more, "missing end marker");
    let payload: Vec<u8> = replies.iter().flat_map(|r| r.payload.clone()).collect();
    assert_eq!(
        STANDARD_NO_PAD.decode(payload).unwrap(),
        *sent,
        "data corrupted"
    );
}

fn head(line: &str) -> &str {
    let end = line.match_indices(';').nth(1).map_or(40, |(i, _)| i + 17);
    &line[..end.min(line.len())]
}

fn render(out: &[DndOutput]) -> Vec<String> {
    let lines: Vec<(String, String)> = out
        .iter()
        .map(|o| match o {
            DndOutput::Reply(r) => {
                let text = osc(r).replace('\\', "\\\\").replace('\x1b', "\\e");
                let control = text.split(';').nth(1).unwrap().to_string();
                (control, format!("reply {text}"))
            }
            DndOutput::Alert(a) => (String::new(), format!("alert {a:?}")),
        })
        .collect();
    let mut shown = vec![];
    for run in lines.chunk_by(|a, b| !a.0.is_empty() && a.0 == b.0) {
        if run.len() >= 3 {
            let all: Vec<&str> = run.iter().map(|l| l.1.as_str()).collect();
            let digest = Sha256::digest(all.join("\n"));
            shown.push(format!(
                "{}... x{} [sha256 {digest:x}]",
                head(&run[0].1),
                run.len()
            ));
            continue;
        }
        for (_, line) in run {
            shown.push(if line.chars().count() > 100 {
                let digest = Sha256::digest(line);
                format!(
                    "{}... [{} chars, sha256 {digest:x}]",
                    head(line),
                    line.len()
                )
            } else {
                line.clone()
            });
        }
    }
    shown
}

fn transcript(script: &str) -> String {
    let mut state = DndState::new(Some("1:local".to_string()));
    let mut parser = Parser::new();
    let mut log = String::new();
    for line in script.lines().filter(|l| !l.trim().is_empty()) {
        log += &format!("{line}\n");
        let words: Vec<&str> = line.split(' ').collect();
        let mut out = vec![];
        let mut tail = None;
        match words[0] {
            w if w.starts_with('#') => continue,
            "machine" => {
                state = DndState::new((words[1] != "unknown").then(|| words[1].to_string()));
            }
            "reset" => state.reset(&mut out),
            "repeat" | ">" => {
                let times = if words[0] == "repeat" {
                    words[1].parse().unwrap()
                } else {
                    1
                };
                let bytes = unescape(line.split_once("> ").unwrap().1);
                let mut all_osc = true;
                for _ in 0..times {
                    all_osc &= feed(&mut state, &mut parser, &bytes, &mut out);
                }
                tail = (!all_osc).then(|| "(not an OSC 72 command)".to_string());
            }
            _ => {
                let event = host_event(&String::from_utf8(unescape(line)).unwrap());
                let consumed = state.host_event(event.clone(), &mut out);
                if consumed {
                    check_data(&event, &out);
                }
                tail = Some(format!("-> {consumed}"));
            }
        }
        for shown in render(&out).into_iter().chain(tail) {
            log += &format!("  {shown}\n");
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

fn client(message: &str) -> BoxedStrategy<Step> {
    prop::string::string_regex(message)
        .unwrap()
        .prop_map(|m| Step::Client(format!("\x1b]72;{m}\x1b\\")))
        .boxed()
}

fn pointer(kind: &'static str) -> BoxedStrategy<Step> {
    let mimes = prop::sample::subsequence(vec!["text/plain", "text/uri-list", "image/png"], 1..=3);
    let ops = prop::sample::select(vec!["copy", "move", "copy+move"]);
    (0..40, 0..20, 0..400, 0..400, ops, mimes)
        .prop_map(move |(x, y, px, py, ops, mimes)| {
            let line = format!("{kind} {x} {y} {px} {py} {ops} {}", mimes.join(" "));
            Step::Host(host_event(&line))
        })
        .boxed()
}

fn answer() -> BoxedStrategy<Step> {
    let result = prop_oneof![
        3 => prop::collection::vec(any::<u8>(), 0..5000).prop_map(Ok),
        1 => Just(Err(DndError::Io)),
    ];
    (0..2u32, result)
        .prop_map(|(serial, result)| Step::Host(DndHostEvent::Data { serial, result }))
        .boxed()
}

fn session() -> impl Strategy<Value = Vec<Step>> {
    let episode = [
        pointer("motion"),
        client("t=m:(o=1|o=2;text/plain|o=1;image/png text/plain)"),
        pointer("drop"),
        client("t=r:(x=1|x=2|x=9|y=1)"),
        answer(),
        client("t=(r:o=1|r|A|a)"),
    ]
    .map(|step| prop::option::weighted(0.85, step))
    .prop_map(|steps| steps.iter().flatten().cloned().collect::<Vec<_>>());
    let noise = prop_oneof![
        3 => client("t=(a|a|m|m|m|r|r|r|q|A|z):m=(0|0|0|0|0|0|0|0|1):x=(0|0|0|0|1|2|-1):o=(1|1|2|0|3);(||text/plain|text/plain text/uri-list|1:other|;;)"),
        1 => pointer("motion"),
        1 => pointer("drop"),
        1 => answer(),
        1 => Just(Step::Host(DndHostEvent::Leave)),
    ];
    let part = prop_oneof![4 => episode, 1 => prop::collection::vec(noise, 1..4)];
    prop::collection::vec(part, 1..8).prop_map(|parts| parts.concat())
}

fn run_steps(steps: Vec<Step>) {
    let mut state = DndState::new(Some("1:local".to_string()));
    let mut parser = Parser::new();
    let (mut open, mut last_serial) = (false, None::<u32>);
    feed(&mut state, &mut parser, b"\x1b]72;t=a\x1b\\", &mut vec![]);
    for step in steps {
        let mut out = vec![];
        let sent = match step {
            Step::Client(bytes) => {
                feed(&mut state, &mut parser, bytes.as_bytes(), &mut out);
                bytes.len()
            }
            Step::Host(mut event) => {
                let sent = match &mut event {
                    DndHostEvent::Data { serial, result } => {
                        *serial += last_serial.unwrap_or(0);
                        result.as_ref().map_or(0, Vec::len)
                    }
                    DndHostEvent::Motion { mimes, .. } | DndHostEvent::Drop { mimes, .. } => {
                        mimes.iter().map(String::len).sum()
                    }
                    DndHostEvent::Leave => 0,
                };
                state.host_event(event, &mut out);
                sent
            }
        };
        for output in &out {
            match output {
                DndOutput::Reply(r) => match r.kind {
                    Some('M') => open = true,
                    Some('m') => open = false,
                    Some('r') => assert!(open, "data reply without an open drop"),
                    _ => {}
                },
                DndOutput::Alert(DndAlert::ReadData { serial, .. }) => {
                    assert!(open, "read request without an open drop");
                    assert!(
                        last_serial.map_or(true, |l| *serial > l),
                        "serial went backwards"
                    );
                    last_serial = Some(*serial);
                }
                DndOutput::Alert(DndAlert::Finish { .. }) => open = false,
                DndOutput::Alert(_) => {}
            }
        }
        let replied: usize = replies(&out).into_iter().map(|r| osc(r).len()).sum();
        assert!(
            replied <= 4096 + 2 * sent,
            "{} reply bytes for {} input bytes",
            replied,
            sent
        );
    }
}

proptest! {
    #[test]
    fn random_sessions_hold_invariants(steps in session()) {
        run_steps(steps);
    }
}
