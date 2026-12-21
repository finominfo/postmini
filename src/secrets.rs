//! Encryption of stored secrets with the Windows account of the user (DPAPI): a copy or a backup of
//! the data directory is useless for others. Other systems have no such service that works without
//! asking; there the files are readable only for the user (see `storage::write_atomic`).

const MARK: &str = "postmini-protected:";

/// The encrypted form, or None when the system cannot encrypt. The result is tried out first:
/// losing data would be worse than storing it as before.
fn protect(data: &[u8]) -> Option<Vec<u8>> {
    let c = os::protect(data)?;
    (os::unprotect(&c).as_deref() == Some(data)).then_some(c)
}

pub fn is_sealed(s: &str) -> bool {
    s.starts_with(MARK)
}

pub fn seal_text(s: &str) -> Option<String> {
    use base64::Engine;
    if s.is_empty() || is_sealed(s) {
        return None;
    }
    Some(format!("{MARK}{}", base64::engine::general_purpose::STANDARD.encode(protect(s.as_bytes())?)))
}

/// None when the text was encrypted by another account or computer
pub fn open_text(s: &str) -> Option<String> {
    use base64::Engine;
    let Some(b) = s.strip_prefix(MARK) else { return Some(s.to_string()) };
    let c = base64::engine::general_purpose::STANDARD.decode(b).ok()?;
    String::from_utf8(os::unprotect(&c)?).ok()
}

pub fn seal_file(data: &[u8]) -> Option<Vec<u8>> {
    let c = protect(data)?;
    Some([MARK.as_bytes(), &c].concat())
}

pub fn open_file(data: Vec<u8>) -> Option<Vec<u8>> {
    match data.strip_prefix(MARK.as_bytes()) {
        Some(c) => os::unprotect(c),
        None => Some(data),
    }
}

#[cfg(windows)]
mod os {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB};

    fn call(data: &[u8], encrypt: bool) -> Option<Vec<u8>> {
        let input = CRYPT_INTEGER_BLOB { cbData: data.len().try_into().ok()?, pbData: data.as_ptr() as *mut u8 };
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        // SAFETY: `input` describes `data`, which is only read; on success the system allocates
        // `out`, which is copied and freed here exactly once
        unsafe {
            let ok = if encrypt {
                CryptProtectData(&input, std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
            } else {
                CryptUnprotectData(&input, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
            };
            if ok == 0 || out.pbData.is_null() {
                return None;
            }
            let r = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            LocalFree(out.pbData as _);
            Some(r)
        }
    }
    pub fn protect(data: &[u8]) -> Option<Vec<u8>> {
        call(data, true)
    }
    pub fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
        call(data, false)
    }
}

#[cfg(not(any(windows, test)))]
mod os {
    pub fn protect(_: &[u8]) -> Option<Vec<u8>> {
        None
    }
    pub fn unprotect(_: &[u8]) -> Option<Vec<u8>> {
        None
    }
}

/// Stand-in for the tests of the storage on other systems
#[cfg(all(test, not(windows)))]
mod os {
    pub fn protect(data: &[u8]) -> Option<Vec<u8>> {
        Some([b"test", &data.iter().map(|b| b ^ 0x55).collect::<Vec<_>>()[..]].concat())
    }
    pub fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
        Some(data.strip_prefix(b"test")?.iter().map(|b| b ^ 0x55).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sealed_data_can_be_opened_again() {
        let s = seal_text("jelszó").unwrap();
        assert!(is_sealed(&s) && !s.contains("jelsz"));
        assert_eq!(open_text(&s).unwrap(), "jelszó");
        assert_eq!(open_text("plain").unwrap(), "plain");
        assert!(seal_text("").is_none() && seal_text(&s).is_none());
        assert!(open_text("postmini-protected:AAAA").is_none() && open_text("postmini-protected:%").is_none());
        let big = vec![7u8; 3_000_000];
        let f = seal_file(&big).unwrap();
        assert!(f != big && open_file(f).unwrap() == big);
        assert_eq!(open_file(b"{}".to_vec()).unwrap(), b"{}");
        assert!(open_file(b"postmini-protected:other".to_vec()).is_none());
    }
}
