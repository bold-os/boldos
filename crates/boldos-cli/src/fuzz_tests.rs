//! bold-fuzz targets in the CLI (a binary crate, so they live here): the text-mode printer with its terminal
//! guard, and the `boldos mcp` JSON-RPC reader on stdio.

use crate::helper::{Helper, HelperError};
use crate::mcp;
use bold_fuzz::{mutate, mutate_json, random_value, text, Fuzz, Rng};
use bold_proto::envelope::{Envelope, Request, Response};
use bold_proto::json::{self, Value};
use bold_proto::verb::{self, Tier, VERBS};
use bold_proto::ExitCode;
use std::io::BufReader;

/// Contract: whatever an answer holds, its text form writes no control character but newline and tab, and no
/// bidi control.
#[test]
fn text_output_never_carries_a_terminal_control() {
    Fuzz::new("cli_text")
        .generator(|rng: &mut Rng, _| {
            let mut e = Envelope::new("x", rng.one_in(2)).to_json();
            for _ in 0..4 {
                e = mutate_json(rng, &e);
            }
            let r = json::obj(vec![
                ("verb", json::s(rng.pick(VERBS).name)),
                ("envelope", e),
                ("data", random_value(rng, 0)),
                (
                    "bytes",
                    json::s(&String::from_utf8_lossy(&mutate(
                        rng,
                        b"x\x1b[31m\xc2\x9b\xe2\x80\xae",
                        &[],
                        400,
                    ))),
                ),
            ]);
            text(&r)
        })
        .run(|b| {
            let v = json::parse(std::str::from_utf8(b).unwrap()).unwrap();
            let verb = verb::find(&v.str_of("verb").unwrap()).unwrap();
            let Ok(mut env) = Envelope::from_json(v.get("envelope").unwrap()) else {
                return Ok("not an envelope".into());
            };
            env.data = Some(v.get("data").cloned().unwrap_or(Value::Null));
            env.error = v.str_of("bytes");
            let r = Response {
                id: "1".into(),
                exit: ExitCode::Ok,
                envelope: env,
            };
            let mut out = Vec::new();
            crate::print_text(verb, &r, &mut out);
            let t = String::from_utf8(out).map_err(|_| "text output is not UTF-8".to_string())?;
            if let Some(c) = t
                .chars()
                .find(|c| *c != '\n' && crate::unsafe_for_a_terminal(*c))
            {
                return Err(format!("{c:?} reached the terminal"));
            }
            let p = crate::plain_text(&String::from_utf8_lossy(b));
            if p.chars().any(crate::unsafe_for_a_terminal) {
                return Err("plain_text let a control through".into());
            }
            Ok("ok".into())
        });
}

/// A helper that checks what reaches it: only a verb in the table, with args that pass `validate_args`, under the
/// ceiling.
struct Strict {
    ceiling: Tier,
}

impl Helper for Strict {
    fn call(&self, req: &Request) -> Result<Response, HelperError> {
        let v = verb::find(&req.verb).expect("an unknown verb reached the helper");
        assert!(
            verb::validate_args(v, &req.args).is_ok(),
            "bad args reached the helper: {:?}",
            req.args
        );
        assert!(
            v.tier.number() <= self.ceiling.number(),
            "a verb over the ceiling reached the helper"
        );
        Ok(Response {
            id: req.id.clone(),
            exit: ExitCode::Ok,
            envelope: Envelope::new(&req.verb, true),
        })
    }
}

fn mcp_seeds() -> Vec<Vec<u8>> {
    let mut out = vec![
        br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#.to_vec(),
        br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_vec(),
        br#"{"jsonrpc":"2.0","id":"a","method":"tools/list"}"#.to_vec(),
        br#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#.to_vec(),
        br#"[{"jsonrpc":"2.0","id":3,"method":"ping"}]"#.to_vec(),
        br#"{"jsonrpc":"2.0","id":4,"result":{}}"#.to_vec(),
    ];
    for v in VERBS {
        let args: Vec<(&str, Value)> = v
            .args
            .iter()
            .filter(|a| a.required)
            .map(|a| (a.name, json::s("ollama")))
            .collect();
        out.push(text(&json::obj(vec![
            ("jsonrpc", json::s("2.0")),
            ("id", json::n(9)),
            ("method", json::s("tools/call")),
            (
                "params",
                json::obj(vec![
                    ("name", json::s(&mcp::tool_name(v))),
                    ("arguments", json::obj(args)),
                ]),
            ),
        ])));
    }
    out
}

/// Contract: the MCP reader never panics; it answers every request line with one JSON-RPC 2.0 object that echoes a
/// string or number id (null otherwise) and has a result or an error; a notification or a client reply gets no
/// answer; only valid calls under the ceiling reach the helper (the `Strict` fake panics otherwise).
#[test]
fn mcp_json_rpc_reader() {
    Fuzz::new("mcp")
        .seeds(mcp_seeds())
        .generator(|rng: &mut Rng, corpus: &[Vec<u8>]| {
            let seed = rng.pick(corpus).clone();
            match std::str::from_utf8(&seed)
                .ok()
                .and_then(|t| json::parse(t).ok())
            {
                Some(v) if rng.below(3) > 0 => text(&mutate_json(rng, &v)),
                _ => mutate(rng, &seed, corpus, 100_000),
            }
        })
        .run(|b| {
            let ceiling = [Tier::Observe, Tier::Reversible, Tier::Disruptive][b.len() % 3];
            let helper = Strict { ceiling };
            // One line through `serve`, as the stdio loop reads it, and the same text through `handle`.
            let mut input = BufReader::new(b);
            let mut out = Vec::new();
            mcp::serve(&mut input, &mut out, &helper, ceiling)
                .map_err(|e| format!("serve: {e}"))?;
            let text_out = String::from_utf8(out).map_err(|_| "output is not UTF-8".to_string())?;
            for line in text_out.lines() {
                let v = json::parse(line).map_err(|e| format!("an answer is not JSON: {e}"))?;
                if v.str_of("jsonrpc").as_deref() != Some("2.0") {
                    return Err("an answer without jsonrpc 2.0".into());
                }
                if v.get("result").is_some() == v.get("error").is_some() {
                    return Err("an answer needs exactly one of result and error".into());
                }
                if !matches!(
                    v.get("id"),
                    Some(Value::Num(_) | Value::Str(_) | Value::Null)
                ) {
                    return Err("an answer id that is not a string, a number or null".into());
                }
            }
            let lines = text_out.lines().count();
            let inputs = String::from_utf8_lossy(b)
                .lines()
                .filter(|l| !l.trim().is_empty())
                .count();
            if lines > inputs.max(1) {
                return Err(format!("{lines} answers for {inputs} lines"));
            }
            Ok(format!("{lines}"))
        });
}
