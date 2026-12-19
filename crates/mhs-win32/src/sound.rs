use std::path::Path;

use crate::error::{Win32Error, Win32Result, path_to_wide_null};
use crate::fs_ops::has_reparse_point_in_path;

const SND_ASYNC: u32 = 0x0001;
const SND_NODEFAULT: u32 = 0x0002;
const SND_FILENAME: u32 = 0x0002_0000;

const MB_ICONHAND: u32 = 0x0000_0010;
const MB_ICONASTERISK: u32 = 0x0000_0040;

#[link(name = "winmm")]
unsafe extern "system" {
    fn PlaySoundW(psz_sound: *const u16, hmod: isize, fdw_sound: u32) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn MessageBeep(u_type: u32) -> i32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundKind {
    Complete,
    Error,
}

pub fn play_system_beep(kind: SoundKind) -> Win32Result<()> {
    let icon = match kind {
        SoundKind::Complete => MB_ICONASTERISK,
        SoundKind::Error => MB_ICONHAND,
    };
    let ok = unsafe { MessageBeep(icon) };
    if ok == 0 {
        return Err(Win32Error::from_last_error("MessageBeep"));
    }
    Ok(())
}

pub fn play_wav_or_system_sound(wav_path: Option<&str>, kind: SoundKind) -> Win32Result<()> {
    if let Some(raw) = wav_path.map(str::trim).filter(|s| !s.is_empty())
        && !raw.starts_with(r"\\")
        && !raw.contains('\0')
    {
        let path = Path::new(raw);
        if path.is_file() && !has_reparse_point_in_path(path) {
            let wide = path_to_wide_null(path)?;
            let ok =
                unsafe { PlaySoundW(wide.as_ptr(), 0, SND_ASYNC | SND_FILENAME | SND_NODEFAULT) };
            if ok != 0 {
                return Ok(());
            }
        }
    }
    play_system_beep(kind)
}

pub fn preview_sound(wav_path: Option<&str>, is_error: bool) -> Win32Result<()> {
    let kind = if is_error {
        SoundKind::Error
    } else {
        SoundKind::Complete
    };
    play_wav_or_system_sound(wav_path, kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_kind_values_distinct() {
        assert_ne!(SoundKind::Complete, SoundKind::Error);
    }
}
