#[cfg(windows)]
use windows::Win32::Foundation::{HLOCAL, LocalFree};
#[cfg(windows)]
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
#[cfg(windows)]
use windows::core::PCWSTR;
#[cfg(windows)]
use zeroize::Zeroize;
use zeroize::Zeroizing;

use crate::error::{AppError, Result};

pub const ENTROPY: &[u8] = b"RoALT/vault/v1";

pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
    protect_with(data, ENTROPY)
}

#[cfg(windows)]
pub fn protect_with(data: &[u8], entropy: &[u8]) -> Result<Vec<u8>> {
    let (input, entropy) = (blob(data)?, blob(entropy)?);
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: the input blobs point at live slices DPAPI only reads; DPAPI fills `out`.
    unsafe {
        CryptProtectData(&input, PCWSTR::null(), Some(&entropy), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
    }
    .map_err(|e| {
        log::error!("DPAPI protect failed: {e}");
        AppError::Crypto
    })?;
    Ok(take(out).to_vec())
}

pub fn unprotect(blob_in: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    unprotect_with(blob_in, ENTROPY)
}

#[cfg(windows)]
pub fn unprotect_with(blob_in: &[u8], entropy: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let (input, entropy) = (blob(blob_in)?, blob(entropy)?);
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: as in `protect`.
    unsafe { CryptUnprotectData(&input, None, Some(&entropy), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out) }
        .map_err(|e| {
            log::error!("DPAPI unprotect failed: {e}");
            AppError::Crypto
        })?;
    Ok(take(out))
}

#[cfg(windows)]
fn blob(data: &[u8]) -> Result<CRYPT_INTEGER_BLOB> {
    let len = u32::try_from(data.len()).map_err(|_| AppError::Crypto)?;
    Ok(CRYPT_INTEGER_BLOB { cbData: len, pbData: data.as_ptr().cast_mut() })
}

#[cfg(windows)]
fn take(out: CRYPT_INTEGER_BLOB) -> Zeroizing<Vec<u8>> {
    if out.pbData.is_null() {
        return Zeroizing::new(Vec::new());
    }
    // SAFETY: on success DPAPI returns `cbData` bytes at `pbData`, allocated with LocalAlloc.
    unsafe {
        let bytes = std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize);
        let copy = Zeroizing::new(bytes.to_vec());
        bytes.zeroize();
        LocalFree(Some(HLOCAL(out.pbData.cast())));
        copy
    }
}

#[cfg(not(windows))]
fn device_key() -> Result<Zeroizing<[u8; 32]>> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::sync::OnceLock;

    static KEY: OnceLock<std::result::Result<[u8; 32], ()>> = OnceLock::new();
    let res = KEY.get_or_init(|| {
        let dir = std::env::var_os("ROALT_DATA_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(crate::default_dir);
        let path = dir.join(".device.key");
        if let Ok(bytes) = std::fs::read(&path)
            && bytes.len() == 32
        {
            let mut k = [0u8; 32];
            k.copy_from_slice(&bytes);
            return Ok(k);
        }
        if std::fs::create_dir_all(&dir).is_err() {
            return Err(());
        }
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        let key = crate::vault::master::random_bytes::<32>();
        let mut f = match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(f) => f,
            Err(_) => {
                // Another thread or process may have created it concurrently.
                if let Ok(bytes) = std::fs::read(&path)
                    && bytes.len() == 32
                {
                    let mut k = [0u8; 32];
                    k.copy_from_slice(&bytes);
                    return Ok(k);
                }
                return Err(());
            }
        };
        if f.write_all(&key).is_err() {
            return Err(());
        }
        Ok(key)
    });
    res.map(Zeroizing::new).map_err(|()| {
        log::error!("Linux local device key could not be loaded or created");
        AppError::Crypto
    })
}

#[cfg(not(windows))]
fn derive_subkey(entropy: &[u8]) -> Result<Zeroizing<[u8; 32]>> {
    use hkdf::Hkdf;
    use sha2::Sha256;

    let master = device_key()?;
    let hk = Hkdf::<Sha256>::new(Some(b"RoALT/linux-dpapi/v1"), master.as_ref());
    let mut okm = Zeroizing::new([0u8; 32]);
    hk.expand(entropy, okm.as_mut()).map_err(|_| AppError::Crypto)?;
    Ok(okm)
}

#[cfg(not(windows))]
pub fn protect_with(data: &[u8], entropy: &[u8]) -> Result<Vec<u8>> {
    let key = derive_subkey(entropy)?;
    crate::vault::master::seal(&key, entropy, data)
}

#[cfg(not(windows))]
pub fn unprotect_with(blob_in: &[u8], entropy: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let key = derive_subkey(entropy)?;
    crate::vault::master::open(&key, entropy, blob_in)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpapi_round_trip() {
        let wrapped = protect(b"data key").unwrap();
        assert_ne!(wrapped.as_slice(), b"data key");
        assert_eq!(unprotect(&wrapped).unwrap().as_slice(), b"data key");
        assert!(matches!(unprotect(b"not a dpapi blob"), Err(AppError::Crypto)));
    }
}
