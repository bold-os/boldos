//! What a verb looks up before it acts: the catalogue with the channels' offers, the app in it, and the answer when one
//! is missing.

use crate::appcatalog::{load_release, Catalog};
use crate::appfiles::receipt;
use crate::Config;
use bold_proto::catalog::App;
use bold_proto::json::{arr, obj, s};
use bold_proto::{Envelope, ExitCode};

/// Read and check `catalog.json` and `components.json` from the release, then lay each channel component's stored,
/// unexpired offer over its pin (`channel::overlay`: version, url, sha256 and size only; everything else, the grant
/// included, stays the release's). A release with no `channel` block reads exactly as `load_release`.
pub fn load(cfg: &Config) -> Result<Catalog, Vec<String>> {
    let mut cat = load_release(cfg)?;
    crate::channel::overlay(cfg, &mut cat);
    Ok(cat)
}

pub(crate) fn fail(
    action: &str,
    exit: ExitCode,
    msg: &str,
    hint: Option<&str>,
) -> (ExitCode, Envelope) {
    (exit, Envelope::fail(action, msg, hint))
}

pub(crate) fn catalogue_or_fail(
    cfg: &Config,
    verb: &str,
) -> Result<Catalog, Box<(ExitCode, Envelope)>> {
    load(cfg).map_err(|p| {
        let mut f = fail(
            verb,
            ExitCode::Internal,
            "the release catalogue is invalid",
            None,
        );
        f.1.data = Some(obj(vec![(
            "problems",
            arr(p.iter().map(|x| s(x)).collect()),
        )]));
        Box::new(f)
    })
}

pub(crate) fn unknown(verb: &str) -> (ExitCode, Envelope) {
    fail(
        verb,
        ExitCode::Usage,
        "unknown catalogue id",
        Some("boldos app"),
    )
}

pub(crate) fn installed_app<'a>(
    cfg: &Config,
    cat: &'a Catalog,
    verb: &str,
    id: &str,
) -> Result<&'a App, Box<(ExitCode, Envelope)>> {
    let Some(app) = cat.app(id) else {
        return Err(Box::new(unknown(verb)));
    };
    if receipt(cfg, id).is_none() {
        return Err(Box::new(fail(
            verb,
            ExitCode::Usage,
            "the app is not installed",
            Some(&format!("boldos app install {id}")),
        )));
    }
    Ok(app)
}
