//! The app catalogue as the signed release ships it. The offers of a channel are laid over it by `applookup::load`.

use crate::Config;
use bold_proto::catalog::{self, App, Component};
use std::fs;

pub struct Catalog {
    pub apps: Vec<App>,
    pub comps: Vec<Component>,
}

impl Catalog {
    pub fn app(&self, id: &str) -> Option<&App> {
        self.apps.iter().find(|a| a.id == id)
    }
    pub fn comp(&self, app: &App) -> Option<&Component> {
        let name = app.component.as_ref()?;
        self.comps.iter().find(|c| &c.name == name)
    }
}

/// The catalogue exactly as the signed release ships it, with no channel offer. A missing file is an empty list.
pub fn load_release(cfg: &Config) -> Result<Catalog, Vec<String>> {
    let read = |name: &str| fs::read_to_string(cfg.catalog.join(name)).ok();
    let apps = match read("catalog.json") {
        Some(t) => catalog::parse_catalog(&t)?,
        None => Vec::new(),
    };
    let comps = match read("components.json") {
        Some(t) => catalog::parse_components(&t)?,
        None => Vec::new(),
    };
    let p = catalog::cross_check(&apps, &comps);
    if p.is_empty() {
        Ok(Catalog { apps, comps })
    } else {
        Err(p)
    }
}
