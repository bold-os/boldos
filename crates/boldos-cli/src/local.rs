//! The verbs the CLI answers itself (`Surfaces::local`), for the command line and `mcp` alike: each reads files or a
//! socket as the caller, so helperd is not asked for the answer.

use crate::helper::Helper;
use crate::{battery, cover, cpu, device, energy, energy_apps, reader, secret, tcc, tokens};
use bold_proto::envelope::Response;
use bold_proto::json::Value;
use bold_proto::time::{now_ms, now_s};
use bold_proto::verb::Verb;
use bold_proto::ExitCode;

/// The answer to a local verb, or None for a verb that helperd answers. `Err` is a bad argument. `uninstall` is local
/// too, and the command line takes it before this.
pub fn answer(v: &Verb, args: &Value, helper: &dyn Helper) -> Option<Result<Response, String>> {
    let seconds = || now_s() as i64;
    let millis = || now_ms().max(0) as u64;
    let envelope = match v.name {
        "energy" => energy::read(helper, seconds()),
        "energy.apps" => energy_apps::read(args, millis()),
        "cpu" => cpu::read(args, millis()),
        "battery" => battery::read(helper, seconds()),
        "tokens" => tokens::read(args, seconds()),
        "tcc" => tcc::read(args, now_ms()),
        "events" | "timeline" => {
            reader::read(v.name, args, &reader::roots(), bold_proto::time::now_ms())
        }
        // These two set their own exit code: `device` is 6 when its daemon does not run.
        "device" => return Some(Ok(device::read())),
        "cover" => return Some(Ok(cover::read())),
        // It reads the owner's own files. It reports and never offers a move.
        "secret.scan" => return Some(Ok(secret::mcp_scan(args))),
        _ => return None,
    };
    Some(envelope.map(|envelope| Response {
        id: String::new(),
        exit: ExitCode::Ok,
        envelope,
    }))
}
