use crate::{Coverage, Error, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexStore {
    pub path: PathBuf,
    pub title_index: bool,
}

impl CodexStore {
    pub const fn new(path: PathBuf) -> Self {
        Self {
            path,
            title_index: true,
        }
    }

    pub const fn without_title_index(path: PathBuf) -> Self {
        Self {
            path,
            title_index: false,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CodexStoreOptions {
    path: PathBuf,
    #[serde(default = "default_true")]
    title_index: bool,
}

const fn default_true() -> bool {
    true
}

impl Serialize for CodexStore {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        if self.title_index {
            self.path.serialize(serializer)
        } else {
            CodexStoreOptions {
                path: self.path.clone(),
                title_index: false,
            }
            .serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for CodexStore {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = CodexStore;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an absolute path string or a { path, title_index } table")
            }

            fn visit_str<E: serde::de::Error>(
                self,
                value: &str,
            ) -> std::result::Result<Self::Value, E> {
                Ok(CodexStore::new(PathBuf::from(value)))
            }

            fn visit_string<E: serde::de::Error>(
                self,
                value: String,
            ) -> std::result::Result<Self::Value, E> {
                Ok(CodexStore::new(PathBuf::from(value)))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let options = CodexStoreOptions::deserialize(
                    serde::de::value::MapAccessDeserializer::new(map),
                )?;
                Ok(CodexStore {
                    path: options.path,
                    title_index: options.title_index,
                })
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStores {
    #[serde(default)]
    antigravity: Vec<PathBuf>,
    #[serde(default)]
    claude: Vec<PathBuf>,
    #[serde(default)]
    codex: Vec<CodexStore>,
    #[serde(default)]
    cursor: Vec<PathBuf>,
    #[serde(default)]
    devin: Vec<PathBuf>,
    #[serde(default)]
    droid: Vec<PathBuf>,
    #[serde(default)]
    opencode: Vec<PathBuf>,
    #[serde(default)]
    pi: Vec<PathBuf>,
    #[serde(default)]
    archive: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Stores {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub antigravity: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub claude: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub codex: Vec<CodexStore>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cursor: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devin: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub droid: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub opencode: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pi: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub archive: Vec<PathBuf>,
}

impl<'de> Deserialize<'de> for Stores {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let raw = RawStores::deserialize(deserializer)?;
        let stores = Self {
            antigravity: raw.antigravity,
            claude: raw.claude,
            codex: raw.codex,
            cursor: raw.cursor,
            devin: raw.devin,
            droid: raw.droid,
            opencode: raw.opencode,
            pi: raw.pi,
            archive: raw.archive,
        };
        stores.first_non_absolute().map_or(Ok(stores), |name| {
            Err(serde::de::Error::custom(format!(
                "stores.{name} entries must be absolute paths"
            )))
        })
    }
}

impl Stores {
    pub const fn is_empty(&self) -> bool {
        self.antigravity.is_empty()
            && self.claude.is_empty()
            && self.codex.is_empty()
            && self.cursor.is_empty()
            && self.devin.is_empty()
            && self.droid.is_empty()
            && self.opencode.is_empty()
            && self.pi.is_empty()
            && self.archive.is_empty()
    }

    pub(crate) const fn has_agent_stores(&self, agent: crate::Agent) -> bool {
        match agent {
            crate::Agent::Antigravity => !self.antigravity.is_empty(),
            crate::Agent::Claude => !self.claude.is_empty(),
            crate::Agent::Codex => !self.codex.is_empty(),
            crate::Agent::Cursor => !self.cursor.is_empty(),
            crate::Agent::Devin => !self.devin.is_empty(),
            crate::Agent::Droid => !self.droid.is_empty(),
            crate::Agent::Opencode => !self.opencode.is_empty(),
            crate::Agent::Pi => !self.pi.is_empty(),
            _ => false,
        }
    }

    fn first_non_absolute(&self) -> Option<&'static str> {
        let slices: [(&'static str, &[PathBuf]); 8] = [
            ("antigravity", &self.antigravity),
            ("claude", &self.claude),
            ("cursor", &self.cursor),
            ("devin", &self.devin),
            ("droid", &self.droid),
            ("opencode", &self.opencode),
            ("pi", &self.pi),
            ("archive", &self.archive),
        ];
        if let Some((name, _)) = slices
            .into_iter()
            .find(|(_, paths)| paths.iter().any(|path| !path.is_absolute()))
        {
            return Some(name);
        }
        self.codex
            .iter()
            .any(|entry| !entry.path.is_absolute())
            .then_some("codex")
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(name) = self.first_non_absolute() {
            return Err(Error::InvalidArgument(format!(
                "stores.{name} entries must be absolute paths"
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Config {
    pub coverage: Coverage,
    pub explicit: bool,
    pub exclude_file: Option<PathBuf>,
    pub stores: Stores,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    coverage: Option<Coverage>,
    exclude_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Stores::is_empty")]
    stores: Stores,
}

const EXCLUDE_FILE: &str = "exclude_file";

pub fn path(home: &Path, env: &BTreeMap<String, String>) -> PathBuf {
    let value = |name: &str| env.get(name).filter(|s| !s.is_empty()).map(PathBuf::from);
    value("SLIMETRAIL_CONFIG").unwrap_or_else(|| {
        value("XDG_CONFIG_HOME")
            .unwrap_or_else(|| home.join(".config"))
            .join("slimetrail/config.toml")
    })
}

/// A config file that was asked for by name may name an exclusion list, so it has to exist.
pub fn locate(home: &Path, env: &BTreeMap<String, String>) -> Result<PathBuf> {
    let path = path(home, env);
    let named = env.get("SLIMETRAIL_CONFIG").is_some_and(|s| !s.is_empty());
    let missing = fs::metadata(&path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    if named && missing {
        return Err(invalid(
            &path,
            &"SLIMETRAIL_CONFIG names it, but it does not exist",
        ));
    }
    Ok(path)
}

fn dangling(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
        && fs::metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

fn invalid(path: &Path, reason: &dyn std::fmt::Display) -> Error {
    Error::InvalidArgument(format!("invalid config file {}: {reason}", path.display()))
}

pub fn load(path: &Path) -> Result<Config> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return if path.ancestors().any(dangling) {
                Err(invalid(
                    path,
                    &"it is a symlink to a file that does not exist",
                ))
            } else {
                Ok(Config::default())
            };
        }
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
            return Err(invalid(path, &"not UTF-8"));
        }
        Err(source) => {
            return Err(Error::Io {
                path: path.into(),
                source,
            });
        }
    };
    let stored: Stored = toml::from_str(&text).map_err(|e| invalid(path, &e.message()))?;
    if stored
        .exclude_file
        .as_ref()
        .is_some_and(|p| !p.is_absolute())
    {
        return Err(invalid(
            path,
            &format!("{EXCLUDE_FILE} must be an absolute path"),
        ));
    }
    Ok(Config {
        coverage: stored.coverage.unwrap_or_default(),
        explicit: stored.coverage.is_some(),
        exclude_file: stored.exclude_file,
        stores: stored.stores,
    })
}

/// Rewriting invalid contents must not drop an exclusion list they might name.
pub fn load_for_rewrite(path: &Path) -> Result<Config> {
    load(path).or_else(|error| {
        let only_coverage = fs::read_to_string(path)
            .ok()
            .and_then(|text| toml::from_str::<toml::Table>(&text).ok())
            .is_some_and(|table| table.keys().all(|key| key == "coverage"));
        if only_coverage {
            Ok(Config::default())
        } else {
            Err(error)
        }
    })
}

pub fn write_coverage(path: &Path, coverage: Coverage) -> Result<()> {
    let existing = load_for_rewrite(path)?;
    let io = |source| Error::Io {
        path: path.into(),
        source,
    };
    let target = if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        fs::canonicalize(path).map_err(io)?
    } else {
        path.to_path_buf()
    };
    let mode = fs::metadata(&target).map_or(0o644, |m| m.permissions().mode() & 0o7777);
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(io)?;
    let text = toml::to_string(&Stored {
        coverage: Some(coverage),
        exclude_file: existing.exclude_file,
        stores: existing.stores,
    })
    .map_err(|e| invalid(path, &e))?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(io)?;
    file.write_all(text.as_bytes()).map_err(io)?;
    fs::set_permissions(file.path(), fs::Permissions::from_mode(mode)).map_err(io)?;
    file.persist(&target).map_err(|e| io(e.error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_prefers_explicit_file_then_xdg_then_home() {
        let home = Path::new("/fixture/home");
        let mut env = BTreeMap::new();
        assert_eq!(
            path(home, &env),
            home.join(".config/slimetrail/config.toml")
        );
        env.insert("XDG_CONFIG_HOME".into(), "/fixture/xdg".into());
        assert_eq!(
            path(home, &env),
            Path::new("/fixture/xdg/slimetrail/config.toml")
        );
        env.insert("SLIMETRAIL_CONFIG".into(), "/fixture/other.toml".into());
        assert_eq!(path(home, &env), Path::new("/fixture/other.toml"));
        env.insert("SLIMETRAIL_CONFIG".into(), String::new());
        assert_eq!(
            path(home, &env),
            Path::new("/fixture/xdg/slimetrail/config.toml")
        );
    }

    #[test]
    fn load_defaults_validates_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nested/config.toml");
        assert_eq!(
            load(&file).unwrap(),
            Config {
                coverage: Coverage::Compact,
                explicit: false,
                exclude_file: None,
                stores: Stores::default(),
            }
        );
        write_coverage(&file, Coverage::Full).unwrap();
        assert_eq!(
            load(&file).unwrap(),
            Config {
                coverage: Coverage::Full,
                explicit: true,
                exclude_file: None,
                stores: Stores::default(),
            }
        );
        fs::write(&file, "# no keys\n").unwrap();
        assert_eq!(load(&file).unwrap(), Config::default());
        fs::write(&file, "coverage = \"compact\"\n").unwrap();
        assert_eq!(
            load(&file).unwrap(),
            Config {
                coverage: Coverage::Compact,
                explicit: true,
                exclude_file: None,
                stores: Stores::default(),
            }
        );
        for bad in [
            "coverage = \"everything\"\n",
            "coverage = 1\n",
            "other = true\n",
            "coverage = ",
            "exclude_file = \"list.json\"\n",
            "exclude_file = \"\"\n",
        ] {
            fs::write(&file, bad).unwrap();
            let message = load(&file).unwrap_err().to_string();
            assert!(message.contains(&file.display().to_string()), "{message}");
        }
    }

    #[test]
    fn writing_coverage_keeps_the_exclude_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        fs::write(&file, "exclude_file = \"/fixture/list.json\"\n").unwrap();
        write_coverage(&file, Coverage::Full).unwrap();
        assert_eq!(
            load(&file).unwrap(),
            Config {
                coverage: Coverage::Full,
                explicit: true,
                exclude_file: Some("/fixture/list.json".into()),
                stores: Stores::default(),
            }
        );
    }

    #[test]
    fn stores_validate_and_survive_coverage_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        fs::write(
            &file,
            concat!(
                "exclude_file = \"/fixture/list.json\"\n",
                "[stores]\n",
                "antigravity = [\"/fixture/agy\"]\n",
                "claude = [\"/fixture/claude-a\", \"/fixture/claude-b\"]\n",
                "codex = [\"/fixture/codex-a\", { path = \"/fixture/codex-b\", title_index = false }]\n",
                "opencode = [\"/fixture/opencode\"]\n",
                "pi = [\"/fixture/pi\"]\n",
                "archive = [\"/fixture/archive\"]\n",
            ),
        )
        .unwrap();
        write_coverage(&file, Coverage::Full).unwrap();
        let loaded = load(&file).unwrap();
        assert_eq!(loaded.coverage, Coverage::Full);
        assert!(loaded.explicit);
        assert_eq!(loaded.exclude_file, Some("/fixture/list.json".into()));
        assert_eq!(loaded.stores.antigravity, [PathBuf::from("/fixture/agy")]);
        assert_eq!(
            loaded.stores.claude,
            [
                PathBuf::from("/fixture/claude-a"),
                PathBuf::from("/fixture/claude-b")
            ]
        );
        assert_eq!(
            loaded.stores.codex,
            [
                CodexStore::new("/fixture/codex-a".into()),
                CodexStore::without_title_index("/fixture/codex-b".into()),
            ]
        );
        assert_eq!(loaded.stores.opencode, [PathBuf::from("/fixture/opencode")]);
        assert_eq!(loaded.stores.pi, [PathBuf::from("/fixture/pi")]);
        assert_eq!(loaded.stores.archive, [PathBuf::from("/fixture/archive")]);

        fs::write(
            &file,
            concat!(
                "[stores]\n",
                "codex = [\n",
                "  { path = \"/fixture/codex-only\", title_index = false },\n",
                "  { path = \"/fixture/codex-default\" },\n",
                "  { path = \"/fixture/codex-explicit\", title_index = true },\n",
                "]\n",
            ),
        )
        .unwrap();
        write_coverage(&file, Coverage::Compact).unwrap();
        assert_eq!(
            load(&file).unwrap().stores.codex,
            [
                CodexStore::without_title_index("/fixture/codex-only".into()),
                CodexStore::new("/fixture/codex-default".into()),
                CodexStore::new("/fixture/codex-explicit".into()),
            ]
        );
        let rewritten = fs::read_to_string(&file).unwrap();
        assert!(
            rewritten.contains("\"/fixture/codex-default\""),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("\"/fixture/codex-explicit\""),
            "{rewritten}"
        );
        assert!(!rewritten.contains("title_index = true"), "{rewritten}");

        for (bad, detail) in [
            ("[stores]\nunknown = [\"/fixture/a\"]\n", "unknown"),
            ("[stores]\nclaude = [\"relative/path\"]\n", "absolute"),
            ("[stores]\nclaude = [\"\"]\n", "absolute"),
            (
                "[stores]\ncodex = [{ path = \"relative\", title_index = false }]\n",
                "absolute",
            ),
            (
                "[stores]\ncodex = [{ path = \"/fixture/a\", extra = true }]\n",
                "extra",
            ),
            ("[stores]\nclaude = \"/fixture/not-a-list\"\n", "sequence"),
        ] {
            fs::write(&file, bad).unwrap();
            let message = load(&file).unwrap_err().to_string();
            assert!(
                message.contains(&file.display().to_string())
                    && message.contains(detail)
                    && !message.contains("StoredCodexStore"),
                "{bad}: {message}"
            );
        }

        let bad_json = r#"{"claude":["relative"]}"#;
        assert!(serde_json::from_str::<Stores>(bad_json).is_err());
        let relative = Stores {
            claude: vec!["relative".into()],
            ..Stores::default()
        };
        assert!(relative.validate().is_err());
    }

    #[test]
    fn only_a_file_with_nothing_but_coverage_is_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        let utf16: Vec<u8> = "exclude_file = \"/fixture/list.json\"\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        for broken in [
            b"coverage = \"everything\"\nexlude_file = \"/fixture/list.json\"\n".as_slice(),
            b"coverage = \"everything\"\n[stores]\nclaude = [\"/fixture/a\"]\n".as_slice(),
            b"[stores]\nclaude = [\"relative\"]\n".as_slice(),
            b"exlude_file = /fixture/list.json\n",
            b"coverage = everything\n",
            &utf16,
        ] {
            fs::write(&file, broken).unwrap();
            let message = write_coverage(&file, Coverage::Full)
                .unwrap_err()
                .to_string();
            assert!(message.contains(&file.display().to_string()), "{message}");
            assert_eq!(fs::read(&file).unwrap(), broken);
        }
        fs::write(&file, "coverage = \"everything\"\n").unwrap();
        write_coverage(&file, Coverage::Full).unwrap();
        assert_eq!(load(&file).unwrap().coverage, Coverage::Full);
    }

    #[test]
    fn load_names_the_file_when_it_is_not_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        fs::write(&file, b"coverage = \"\xff\"\n").unwrap();
        let message = load(&file).unwrap_err().to_string();
        assert_eq!(
            message,
            format!(
                "invalid argument: invalid config file {}: not UTF-8",
                file.display()
            )
        );
    }

    #[test]
    fn write_coverage_follows_symlinks_keeps_mode_and_defaults_to_0644() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("dotfiles/real.toml");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "# note\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.path().join("config.toml");
        symlink(&target, &link).unwrap();
        write_coverage(&link, Coverage::Full).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "coverage = \"full\"\n"
        );
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let fresh = dir.path().join("new/config.toml");
        write_coverage(&fresh, Coverage::Compact).unwrap();
        assert_eq!(
            fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o644
        );
        let dangling = dir.path().join("dangling.toml");
        symlink(dir.path().join("missing/none.toml"), &dangling).unwrap();
        let message = write_coverage(&dangling, Coverage::Full)
            .unwrap_err()
            .to_string();
        assert!(
            message.contains(&dangling.display().to_string()),
            "{message}"
        );
    }
}
