use crate::{Result, Roots};
use std::{collections::BTreeMap, path::Path};

pub fn resolve_roots(home: &Path, env: &BTreeMap<String, String>) -> Result<Roots> {
    let mut vars = env.clone();
    vars.remove("ANTIGRAVITY_APP_DATA_DIR");
    if let Some(value) = vars.remove("ANTIGRAVITY_DATA_DIR") {
        vars.insert("ANTIGRAVITY_APP_DATA_DIR".into(), value);
    }
    Ok(slugline::resolve_roots(home, &vars)?)
}
