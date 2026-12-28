// SPDX-License-Identifier: GPL-3.0-only

use cosmic_gpui::MenuEntry;
use gpui::SharedString;
use std::path::{Path, PathBuf};

use crate::config::ConfigState;
use crate::{
    AbRepeat, FileClearRecents, FileClose, FileOpen, FileOpenRecent, FolderClearRecents,
    FolderClose, FolderOpen, FolderOpenRecent, NextFrame, PreviousFrame, Quit, fl,
};

fn format_path(path: &Path) -> String {
    if let Some(home) = std::env::home_dir()
        && let Ok(part) = path.strip_prefix(home)
    {
        return format!("~/{}", part.display());
    }
    path.display().to_string()
}

/// `recent`, followed by a way to forget them, if there are any.
fn with_clear(mut recent: Vec<MenuEntry>, clear: MenuEntry) -> Vec<MenuEntry> {
    if !recent.is_empty() {
        recent.push(MenuEntry::Divider);
        recent.push(clear);
    }
    recent
}

pub fn menus(
    config_state: &ConfigState,
    projects: &[(String, PathBuf)],
    ab_repeat: &Option<(Option<f64>, Option<f64>)>,
    has_video: bool,
) -> Vec<(SharedString, Vec<MenuEntry>)> {
    let recent_files = config_state
        .recent_files
        .iter()
        .enumerate()
        .map(|(index, url)| {
            let label = url
                .to_file_path()
                .map_or_else(|()| url.to_string(), |path| format_path(&path));
            MenuEntry::new(label, FileOpenRecent(index))
        })
        .collect();
    let recent_folders = config_state
        .recent_projects
        .iter()
        .enumerate()
        .map(|(index, path)| MenuEntry::new(format_path(path), FolderOpenRecent(index)))
        .collect();
    let open_folders = projects
        .iter()
        .enumerate()
        .map(|(index, (name, _))| MenuEntry::new(name.clone(), FolderClose(index)))
        .collect();

    let file = vec![
        MenuEntry::new(fl!("open-media"), FileOpen),
        MenuEntry::submenu(
            fl!("open-recent-media"),
            with_clear(
                recent_files,
                MenuEntry::new(fl!("clear-recent"), FileClearRecents),
            ),
        ),
        MenuEntry::new(fl!("close-file"), FileClose),
        MenuEntry::Divider,
        MenuEntry::new(fl!("open-media-folder"), FolderOpen),
        MenuEntry::submenu(
            fl!("open-recent-media-folder"),
            with_clear(
                recent_folders,
                MenuEntry::new(fl!("clear-recent"), FolderClearRecents),
            ),
        ),
        MenuEntry::submenu(fl!("close-media-folder"), open_folders),
        MenuEntry::Divider,
        MenuEntry::new(fl!("quit"), Quit),
    ];

    let mut playback = Vec::new();
    if has_video {
        playback.push(MenuEntry::new(fl!("next-frame"), NextFrame));
        playback.push(MenuEntry::new(fl!("previous-frame"), PreviousFrame));
    }
    let ab = match ab_repeat {
        None => fl!("ab-repeat-set-a"),
        Some((_, None)) => fl!("ab-repeat-set-b"),
        Some((_, Some(_))) => fl!("ab-repeat-clear"),
    };
    playback.push(MenuEntry::new(ab, AbRepeat));

    vec![
        (fl!("file").into(), file),
        (fl!("playback").into(), playback),
    ]
}
