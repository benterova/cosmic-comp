// SPDX-License-Identifier: GPL-3.0-only

//! Name and icon of an application, from its desktop file.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppInfo {
    pub name: String,
    /// Name in the icon theme or a path
    pub icon: String,
}

static KNOWN: LazyLock<Mutex<HashMap<String, Option<AppInfo>>>> = LazyLock::new(Default::default);

/// `None` if there is no desktop file for `app_id`. Only the first time for an application this
/// reads files.
pub fn app_info(app_id: &str) -> Option<AppInfo> {
    let mut known = KNOWN.lock().unwrap();
    known
        .entry(app_id.to_owned())
        .or_insert_with(|| find(app_id, &directories(), &languages()))
        .clone()
}

fn directories() -> Vec<PathBuf> {
    let var = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    let home = var("XDG_DATA_HOME")
        .or_else(|| Some(format!("{}/.local/share", var("HOME")?)))
        .into_iter();
    let system = var("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let system = system.split(':').map(String::from).collect::<Vec<_>>();
    home.chain(system)
        .map(|dir| Path::new(&dir).join("applications"))
        .collect()
}

/// For example `de_DE` and `de`
fn languages() -> Vec<String> {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .unwrap_or_default();
    let locale = locale.split(['.', '@']).next().unwrap_or_default();
    let mut languages = vec![locale.to_owned()];
    languages.extend(locale.split_once('_').map(|(language, _)| language.into()));
    languages
}

fn find(app_id: &str, directories: &[PathBuf], languages: &[String]) -> Option<AppInfo> {
    // It comes from the client, and must not lead anywhere else.
    if app_id.is_empty() || app_id.contains('/') {
        return None;
    }
    let read = |path: &Path| {
        let text = std::fs::read_to_string(path).ok()?;
        parse(&text, languages)
    };
    let direct = [app_id.to_owned(), app_id.to_lowercase()];
    let by_name = directories
        .iter()
        .flat_map(|dir| {
            direct
                .iter()
                .map(move |id| dir.join(format!("{id}.desktop")))
        })
        .find_map(|path| read(&path));
    if let Some((info, _)) = by_name {
        return Some(info);
    }
    directories
        .iter()
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flatten()
        .filter_map(|entry| read(&entry.ok()?.path()))
        .find(|(_, class)| {
            class
                .as_ref()
                .is_some_and(|class| class.eq_ignore_ascii_case(app_id))
        })
        .map(|(info, _)| info)
}

/// The application and its `StartupWMClass`
fn parse(text: &str, languages: &[String]) -> Option<(AppInfo, Option<String>)> {
    let entries = text
        .lines()
        .skip_while(|line| line.trim() != "[Desktop Entry]")
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim(), value.trim()))
        .collect::<HashMap<_, _>>();
    let name = languages
        .iter()
        .find_map(|language| entries.get(format!("Name[{language}]").as_str()))
        .or_else(|| entries.get("Name"))?;
    let info = AppInfo {
        name: name.to_string(),
        icon: entries.get("Icon").copied().unwrap_or_default().to_owned(),
    };
    Some((info, entries.get("StartupWMClass").map(|s| s.to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_main_section() {
        let text = "# x\n[Desktop Entry]\nName=Files\nName[de]=Dateien\nIcon=org.files\n\
                    StartupWMClass=Files\n[Desktop Action new]\nName=New window\n";
        let name = |language: &str| parse(text, &[language.into()]).unwrap().0.name;
        assert_eq!(name("de"), "Dateien");
        assert_eq!(name("fr"), "Files");
        let (info, class) = parse(text, &[]).unwrap();
        assert_eq!(
            (info.icon.as_str(), class.as_deref()),
            ("org.files", Some("Files"))
        );
        assert!(parse("Name=x", &[]).is_none());
    }

    #[test]
    fn does_not_leave_the_directory() {
        assert_eq!(find("../../etc/x", &[PathBuf::from("/")], &[]), None);
        assert_eq!(find("", &[PathBuf::from("/")], &[]), None);
    }
}
