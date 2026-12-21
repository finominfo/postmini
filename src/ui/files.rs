//! Native file dialogs on Windows (rfd). On other platforms the UI falls back to path text fields.

pub fn can_browse() -> bool {
    cfg!(windows)
}

#[cfg(windows)]
pub fn pick_file(filters: &[(&str, &[&str])]) -> Option<String> {
    let mut d = rfd::FileDialog::new();
    for (n, ext) in filters {
        d = d.add_filter(*n, ext);
    }
    d.pick_file().map(|p| p.to_string_lossy().into_owned())
}

#[cfg(windows)]
pub fn pick_files(filters: &[(&str, &[&str])]) -> Vec<String> {
    let mut d = rfd::FileDialog::new();
    for (n, ext) in filters {
        d = d.add_filter(*n, ext);
    }
    d.pick_files().unwrap_or_default().into_iter().map(|p| p.to_string_lossy().into_owned()).collect()
}

#[cfg(windows)]
pub fn save_file(default_name: &str, filters: &[(&str, &[&str])]) -> Option<String> {
    let mut d = rfd::FileDialog::new().set_file_name(default_name);
    for (n, ext) in filters {
        d = d.add_filter(*n, ext);
    }
    d.save_file().map(|p| p.to_string_lossy().into_owned())
}

#[cfg(windows)]
pub fn pick_folder() -> Option<String> {
    rfd::FileDialog::new().pick_folder().map(|p| p.to_string_lossy().into_owned())
}

#[cfg(not(windows))]
pub fn pick_file(_: &[(&str, &[&str])]) -> Option<String> {
    None
}
#[cfg(not(windows))]
pub fn pick_files(_: &[(&str, &[&str])]) -> Vec<String> {
    vec![]
}
#[cfg(not(windows))]
pub fn save_file(_: &str, _: &[(&str, &[&str])]) -> Option<String> {
    None
}
#[cfg(not(windows))]
pub fn pick_folder() -> Option<String> {
    None
}

/// Files chosen for an upload in this session, until the settings remember them
static CHOSEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Like `pick_file`, for a file that a request sends. Choosing it here is the user's consent to read it.
pub fn pick_upload() -> Option<String> {
    let f = pick_file(&[])?;
    CHOSEN.lock().unwrap_or_else(|e| e.into_inner()).push(f.clone());
    Some(f)
}

pub fn take_chosen() -> Vec<String> {
    std::mem::take(&mut *CHOSEN.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Shown before there is a window
pub fn message(text: &str) {
    #[cfg(windows)]
    {
        let _ = rfd::MessageDialog::new().set_level(rfd::MessageLevel::Warning).set_title("postmini").set_description(text).show();
    }
    #[cfg(not(windows))]
    let _ = text;
}

pub fn open_folder(path: &std::path::Path) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(path).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}
