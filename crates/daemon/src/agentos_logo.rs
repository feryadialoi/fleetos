//! The logo of AgentOS in the color of the dragon its person chose (specs/agentos.md R-012).
//! AgentOS keeps that color in its own configuration, as `mascotColor`.

use std::path::{Path, PathBuf};

use serde::Deserialize;

/// The left and the right half for each dragon. Onyx is the official gray, as in `logo/agentos.svg`.
const COLORS: [(&str, &str, &str); 11] = [
    ("green", "#2fb98f", "#1f7c60"),
    ("cyan", "#36bed6", "#247f8f"),
    ("blue", "#5494f5", "#3863a4"),
    ("violet", "#9e7af5", "#6a52a4"),
    ("pink", "#ec70b0", "#9e4b76"),
    ("red", "#e85c56", "#9e4440"),
    ("gold", "#ecb23e", "#9e772a"),
    ("onyx", "#b9bbc3", "#6d7079"),
    ("obsidian", "#868c9e", "#a73a46"),
    ("midnight", "#869cd8", "#684ec4"),
    ("shadow", "#9c86be", "#30847c"),
];

/// The drawing, in the two grays.
const GRAY: &str = include_str!("../../cli/web/logo/agentos.svg");

/// The configuration AgentOS has for this person: as AgentOS finds it, also when it is not there.
pub fn config() -> Option<PathBuf> {
    if let Some(file) = std::env::var_os("AGENTOS_USER_CONFIG") {
        return Some(PathBuf::from(file)).filter(|f| !f.as_os_str().is_empty());
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(Path::new(&home).join(".config/agentos/agentos.jsonc"))
}

/// The color `file` names, if it names one. An error when it cannot be read as it is now, such as
/// in the middle of an edit. The file can hold keys, so the error says nothing of what is in it.
pub fn color(file: &Path) -> Result<Option<String>, ()> {
    #[derive(Deserialize)]
    struct Config {
        #[serde(rename = "mascotColor")]
        color: Option<String>,
    }
    match std::fs::read_to_string(file) {
        Ok(text) => json5::from_str::<Config>(&text).map(|c| c.color).map_err(|_| ()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

/// The logo in the color chosen on this computer; `None` when none is, or none that is known here.
pub fn chosen() -> Option<String> {
    let color = color(&config()?).ok()??;
    let (_, left, right) = COLORS.iter().find(|(name, ..)| *name == color)?;
    let (_, gray, deep) = COLORS[7];
    Some(GRAY.replace(gray, left).replace(deep, right))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_drawing_has_the_two_grays_it_is_colored_by() {
        let (name, left, right) = COLORS[7];
        assert_eq!(name, "onyx");
        assert_eq!((GRAY.matches(left).count(), GRAY.matches(right).count()), (1, 1));
    }

    #[test]
    fn a_color_is_read_as_agentos_writes_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("agentos.jsonc");
        assert_eq!(color(&file), Ok(None), "no file");
        let read = |text: &str| {
            std::fs::write(&file, text).expect("write");
            color(&file)
        };
        assert_eq!(read("{\n  // the dragon\n  \"mascotColor\": \"gold\", /* mine */\n}"), Ok(Some("gold".into())));
        assert_eq!(read("{ \"model\": \"a/b\" }"), Ok(None));
        assert_eq!(read("{ \"mascotColor\": "), Err(()));
    }
}
