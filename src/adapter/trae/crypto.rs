//! Authenticated raw-key pages and committed WAL replay for the supported Trae profile.

#[cfg(not(target_os = "macos"))]
use aes::cipher::BlockDecrypt;
use aes::cipher::generic_array::GenericArray;
#[cfg(any(test, not(target_os = "macos")))]
use aes::{
    Aes256,
    cipher::{BlockEncrypt, KeyInit},
};
use anyhow::{Result, ensure};
use hmac::Hmac;
#[cfg(any(test, not(target_os = "macos")))]
use hmac::Mac;
use sha2::Sha512;
use zeroize::Zeroizing;

pub(super) const PAGE: usize = 4096;
const RESERVE: usize = 80;
const BODY_END: usize = PAGE - RESERVE;

struct Cipher {
    #[cfg(target_os = "macos")]
    key: Zeroizing<[u8; 32]>,
    #[cfg(not(target_os = "macos"))]
    aes: Aes256,
    #[cfg(any(test, not(target_os = "macos")))]
    mac: Hmac<Sha512>,
    #[cfg(target_os = "macos")]
    mac_key: Zeroizing<[u8; 32]>,
}
impl Cipher {
    fn new(key: &[u8; 32], salt: &[u8]) -> Self {
        let mut masked = [0; 16];
        for (out, byte) in masked.iter_mut().zip(salt) {
            *out = byte ^ 0x3a;
        }
        let mut mac = Zeroizing::new([0; 32]);
        pbkdf2::pbkdf2_hmac::<Sha512>(key, &masked, 2, &mut *mac);
        Self {
            #[cfg(target_os = "macos")]
            key: Zeroizing::new(*key),
            #[cfg(not(target_os = "macos"))]
            aes: Aes256::new(GenericArray::from_slice(key)),
            #[cfg(any(test, not(target_os = "macos")))]
            mac: <Hmac<Sha512> as Mac>::new_from_slice(&*mac).expect("fixed HMAC key"),
            #[cfg(target_os = "macos")]
            mac_key: mac,
        }
    }
    #[cfg(any(test, not(target_os = "macos")))]
    fn tag(&self, body: &[u8], number: u32) -> Hmac<Sha512> {
        let mut mac = self.mac.clone();
        mac.update(body);
        mac.update(&number.to_le_bytes());
        mac
    }
    fn authentication_tag(&self, body: &[u8], number: u32) -> [u8; 64] {
        #[cfg(target_os = "macos")]
        {
            let mut authenticated = [0u8; PAGE + 4];
            let len = body.len();
            authenticated[..len].copy_from_slice(body);
            authenticated[len..len + 4].copy_from_slice(&number.to_le_bytes());
            let mut output = [0u8; 64];
            // Callers pass a bounded page body; CommonCrypto writes the fixed SHA-512 output.
            unsafe {
                CCHmac(
                    4,
                    self.mac_key.as_ptr(),
                    self.mac_key.len(),
                    authenticated.as_ptr(),
                    len + 4,
                    output.as_mut_ptr(),
                );
            }
            output
        }
        #[cfg(not(target_os = "macos"))]
        self.tag(body, number).finalize().into_bytes().into()
    }
    fn decrypt(&self, page: &[u8], number: u32) -> Result<Zeroizing<Vec<u8>>> {
        ensure!(
            page.len() == PAGE && number != 0,
            "incomplete encrypted page"
        );
        let start = if number == 1 { 16 } else { 0 };
        #[cfg(not(target_os = "macos"))]
        self.tag(&page[start..BODY_END + 16], number)
            .verify_slice(&page[BODY_END + 16..])
            .map_err(|_| anyhow::anyhow!("Trae page authentication failed"))?;
        #[cfg(target_os = "macos")]
        {
            let expected = self.authentication_tag(&page[start..BODY_END + 16], number);
            let computed = hmac::digest::CtOutput::<Hmac<Sha512>>::new(
                GenericArray::clone_from_slice(&expected),
            );
            let stored = hmac::digest::CtOutput::<Hmac<Sha512>>::new(
                GenericArray::clone_from_slice(&page[BODY_END + 16..]),
            );
            ensure!(computed == stored, "Trae page authentication failed");
        }
        let mut plain = Zeroizing::new(vec![0; PAGE]);
        #[cfg(target_os = "macos")]
        system_cbc(
            1,
            &self.key,
            &page[BODY_END..BODY_END + 16],
            &page[start..BODY_END],
            &mut plain[start..BODY_END],
        )?;
        #[cfg(not(target_os = "macos"))]
        {
            let mut previous = [0; 16];
            previous.copy_from_slice(&page[BODY_END..BODY_END + 16]);
            // CBC decryption blocks are independent until the preceding ciphertext is XORed in.
            for (source, target) in page[start..BODY_END]
                .chunks(16 * 8)
                .zip(plain[start..BODY_END].chunks_mut(16 * 8))
            {
                let mut blocks = [GenericArray::default(); 8];
                let count = source.len() / 16;
                for (block, bytes) in blocks.iter_mut().zip(source.chunks_exact(16)) {
                    block.copy_from_slice(bytes);
                }
                self.aes.decrypt_blocks(&mut blocks[..count]);
                for ((block, ciphertext), plaintext) in blocks
                    .iter()
                    .zip(source.chunks_exact(16))
                    .zip(target.chunks_exact_mut(16))
                {
                    for i in 0..16 {
                        plaintext[i] = block[i] ^ previous[i];
                    }
                    previous.copy_from_slice(ciphertext);
                }
                for block in &mut blocks {
                    block.as_mut_slice().fill(0);
                }
            }
        }
        if number == 1 {
            plain[..16].copy_from_slice(b"SQLite format 3\0");
            ensure!(
                plain[16..18] == [0x10, 0] && plain[20] == RESERVE as u8,
                "unsupported Trae page profile"
            );
        }
        Ok(plain)
    }
}

#[cfg(target_os = "macos")]
#[link(name = "System")]
unsafe extern "C" {
    fn CCHmac(
        algorithm: u32,
        key: *const u8,
        key_length: usize,
        data: *const u8,
        data_length: usize,
        output: *mut u8,
    );
    fn CC_SHA256_Init(context: *mut Sha256Context) -> i32;
    fn CC_SHA256_Update(context: *mut Sha256Context, data: *const u8, length: u32) -> i32;
    fn CC_SHA256_Final(output: *mut u8, context: *mut Sha256Context) -> i32;
    fn CCCrypt(
        operation: u32,
        algorithm: u32,
        options: u32,
        key: *const u8,
        key_length: usize,
        iv: *const u8,
        input: *const u8,
        input_length: usize,
        output: *mut u8,
        output_capacity: usize,
        written: *mut usize,
    ) -> i32;
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct Sha256Context {
    count: [u32; 2],
    hash: [u32; 8],
    buffer: [u32; 16],
}

pub(super) struct FileDigest {
    #[cfg(target_os = "macos")]
    context: Sha256Context,
    #[cfg(not(target_os = "macos"))]
    context: sha2::Sha256,
}
impl FileDigest {
    pub(super) fn new() -> Result<Self> {
        #[cfg(target_os = "macos")]
        {
            let mut context = Sha256Context {
                count: [0; 2],
                hash: [0; 8],
                buffer: [0; 16],
            };
            // Layout follows CommonDigest.h; the context is exclusively owned by this hasher.
            ensure!(
                unsafe { CC_SHA256_Init(&mut context) } == 1,
                "SHA-256 initialization failed"
            );
            Ok(Self { context })
        }
        #[cfg(not(target_os = "macos"))]
        {
            use sha2::Digest;
            Ok(Self {
                context: sha2::Sha256::new(),
            })
        }
    }
    pub(super) fn update(&mut self, data: &[u8]) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            let len = u32::try_from(data.len())?;
            // The borrowed input and exclusively borrowed context remain valid through the call.
            ensure!(
                unsafe { CC_SHA256_Update(&mut self.context, data.as_ptr(), len) } == 1,
                "SHA-256 update failed"
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            use sha2::Digest;
            self.context.update(data);
        }
        Ok(())
    }
    pub(super) fn finish(self) -> Result<[u8; 32]> {
        #[cfg(target_os = "macos")]
        {
            let mut context = self.context;
            let mut output = [0; 32];
            // CommonCrypto writes exactly the SHA-256 digest into the fixed output buffer.
            ensure!(
                unsafe { CC_SHA256_Final(output.as_mut_ptr(), &mut context) } == 1,
                "SHA-256 finalization failed"
            );
            Ok(output)
        }
        #[cfg(not(target_os = "macos"))]
        {
            use sha2::Digest;
            Ok(self.context.finalize().into())
        }
    }
}

#[cfg(target_os = "macos")]
fn system_cbc(
    operation: u32,
    key: &[u8; 32],
    iv: &[u8],
    input: &[u8],
    output: &mut [u8],
) -> Result<()> {
    ensure!(
        iv.len() == 16 && input.len() == output.len() && input.len().is_multiple_of(16),
        "invalid AES page buffers"
    );
    let mut written = 0;
    // All buffers remain alive through the call; CBC input is block-aligned with padding disabled.
    let status = unsafe {
        CCCrypt(
            operation,
            0,
            0,
            key.as_ptr(),
            key.len(),
            iv.as_ptr(),
            input.as_ptr(),
            input.len(),
            output.as_mut_ptr(),
            output.len(),
            &mut written,
        )
    };
    ensure!(
        status == 0 && written == input.len(),
        "system AES page operation failed"
    );
    Ok(())
}

fn be(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().expect("checked word"))
}
fn checksum(bytes: &[u8], mut state: [u32; 2], little: bool) -> [u32; 2] {
    for pair in bytes.chunks_exact(8) {
        let word = |b: &[u8]| {
            if little {
                u32::from_le_bytes(b.try_into().unwrap())
            } else {
                be(b)
            }
        };
        state[0] = state[0]
            .wrapping_add(word(&pair[..4]))
            .wrapping_add(state[1]);
        state[1] = state[1]
            .wrapping_add(word(&pair[4..]))
            .wrapping_add(state[0]);
    }
    state
}

#[cfg(test)]
pub(super) fn decrypt(
    main: &[u8],
    wal: &[u8],
    key: &[u8; 32],
    cap: usize,
) -> Result<Zeroizing<Vec<u8>>> {
    ensure!(
        !main.is_empty() && main.len().is_multiple_of(PAGE) && main.len() <= cap,
        "invalid or over-budget Trae database"
    );
    let cipher = Cipher::new(key, &main[..16]);
    let mut plain = Zeroizing::new(Vec::with_capacity(main.len()));
    for (index, page) in main.chunks_exact(PAGE).enumerate() {
        plain.extend_from_slice(&cipher.decrypt(page, u32::try_from(index + 1)?)?);
    }
    if wal.is_empty() {
        return Ok(plain);
    }
    ensure!(wal.len() >= 32, "incomplete Trae WAL header");
    let magic = be(&wal[..4]);
    ensure!(
        (magic == 0x377f0682 || magic == 0x377f0683)
            && be(&wal[4..8]) == 3007000
            && be(&wal[8..12]) == PAGE as u32,
        "unsupported Trae WAL format"
    );
    let little = magic == 0x377f0682;
    let mut sum = checksum(&wal[..24], [0, 0], little);
    ensure!(
        sum == [be(&wal[24..28]), be(&wal[28..32])],
        "Trae WAL header checksum failed"
    );
    let mut committed = 0;
    let mut pages = 0;
    let mut valid = 0;
    for frame in wal[32..].chunks(PAGE + 24) {
        if frame.len() != PAGE + 24 || frame[8..16] != wal[16..24] {
            break;
        }
        let number = be(&frame[..4]);
        ensure!(
            number != 0 && (number as usize) <= cap / PAGE,
            "Trae WAL page exceeds budget"
        );
        sum = checksum(&frame[..8], sum, little);
        sum = checksum(&frame[24..], sum, little);
        ensure!(
            sum == [be(&frame[16..20]), be(&frame[20..24])],
            "Trae WAL frame checksum failed"
        );
        // Uncommitted frames are authenticated too; a matching-generation corrupt tail is refused.
        cipher.decrypt(&frame[24..], number)?;
        valid += 1;
        let commit = be(&frame[4..8]) as usize;
        if commit != 0 {
            ensure!(commit <= cap / PAGE, "Trae WAL commit exceeds budget");
            committed = valid;
            pages = commit;
        }
    }
    for frame in wal[32..].chunks_exact(PAGE + 24).take(committed) {
        let number = be(&frame[..4]);
        let end = number as usize * PAGE;
        if end > plain.len() {
            plain.resize(end, 0);
        }
        plain[end - PAGE..end].copy_from_slice(&cipher.decrypt(&frame[24..], number)?);
    }
    if committed != 0 {
        plain.resize(pages * PAGE, 0);
    }
    Ok(plain)
}

#[cfg(test)]
pub(super) fn encrypt(plain: &[u8], key: &[u8; 32]) -> Result<Vec<u8>> {
    use rand::RngCore;
    ensure!(
        !plain.is_empty() && plain.len().is_multiple_of(PAGE) && plain[20] == RESERVE as u8,
        "unsupported plaintext Trae page layout"
    );
    let mut salt = [0; 16];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    let cipher = Cipher::new(key, &salt);
    let aes = Aes256::new(GenericArray::from_slice(key));
    let mut output = Vec::with_capacity(plain.len());
    for (index, page) in plain.chunks_exact(PAGE).enumerate() {
        let number = u32::try_from(index + 1)?;
        let start = if number == 1 { 16 } else { 0 };
        let mut encrypted = [0; PAGE];
        if number == 1 {
            encrypted[..16].copy_from_slice(&salt);
        }
        let mut previous = [0; 16];
        rand::rngs::OsRng.fill_bytes(&mut previous);
        encrypted[BODY_END..BODY_END + 16].copy_from_slice(&previous);
        for (source, target) in page[start..BODY_END]
            .chunks_exact(16)
            .zip(encrypted[start..BODY_END].chunks_exact_mut(16))
        {
            let mut block = GenericArray::clone_from_slice(source);
            for i in 0..16 {
                block[i] ^= previous[i];
            }
            aes.encrypt_block(&mut block);
            target.copy_from_slice(&block);
            previous.copy_from_slice(&block);
        }
        let tag = cipher
            .tag(&encrypted[start..BODY_END + 16], number)
            .finalize()
            .into_bytes();
        encrypted[BODY_END + 16..].copy_from_slice(&tag);
        output.extend_from_slice(&encrypted);
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn page(fill: u8) -> Vec<u8> {
        let mut p = vec![fill; PAGE];
        p[..16].copy_from_slice(b"SQLite format 3\0");
        p[16..18].copy_from_slice(&[0x10, 0]);
        p[20] = 80;
        p[BODY_END..].fill(0);
        p
    }
    #[test]
    fn streaming_file_digest_matches_rust_digest_across_chunk_boundaries() {
        use sha2::{Digest, Sha256};
        let data = vec![0xa5; 8193];
        let mut hasher = FileDigest::new().unwrap();
        for chunk in data.chunks(127) {
            hasher.update(chunk).unwrap();
        }
        assert_eq!(
            hasher.finish().unwrap(),
            <[u8; 32]>::from(Sha256::digest(&data))
        );
        assert_eq!(
            FileDigest::new().unwrap().finish().unwrap(),
            <[u8; 32]>::from(Sha256::digest([]))
        );
    }
    #[test]
    fn file_encryption_matches_portable_page_contract() {
        use aes::cipher::BlockDecrypt;
        let key = [0x92; 32];
        let plain = [page(7), page(9)].concat();
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("plain.db");
        let target = dir.path().join("encrypted.db");
        std::fs::write(&source, &plain).unwrap();
        encrypt_to(&source, &target, &key, plain.len()).unwrap();
        let encrypted = std::fs::read(&target).unwrap();
        assert_eq!(encrypted.len(), plain.len());
        let cipher = Cipher::new(&key, &encrypted[..16]);
        let aes = Aes256::new(GenericArray::from_slice(&key));
        // Independent portable primitives catch matching errors in the system encrypt/decrypt pair.
        for (index, page) in encrypted.chunks_exact(PAGE).enumerate() {
            let number = u32::try_from(index + 1).unwrap();
            let start = if number == 1 { 16 } else { 0 };
            cipher
                .tag(&page[start..BODY_END + 16], number)
                .verify_slice(&page[BODY_END + 16..])
                .unwrap();
            let mut previous = [0u8; 16];
            previous.copy_from_slice(&page[BODY_END..BODY_END + 16]);
            for (offset, bytes) in page[start..BODY_END].chunks_exact(16).enumerate() {
                let mut block = GenericArray::clone_from_slice(bytes);
                aes.decrypt_block(&mut block);
                for i in 0..16 {
                    block[i] ^= previous[i];
                }
                let position = index * PAGE + start + offset * 16;
                assert_eq!(block.as_slice(), &plain[position..position + 16]);
                previous.copy_from_slice(bytes);
            }
        }
    }
    #[test]
    fn authenticated_pages_and_committed_wal_reject_tampering() {
        let key = [0x91; 32];
        let original = page(7);
        let main = encrypt(&original, &key).unwrap();
        assert_eq!(&*decrypt(&main, &[], &key, PAGE * 4).unwrap(), &original);
        assert!(decrypt(&main, &[], &[0; 32], PAGE * 4).is_err());
        let mut corrupt = main.clone();
        corrupt[100] ^= 1;
        assert!(decrypt(&corrupt, &[], &key, PAGE * 4).is_err());
        let cipher = Cipher::new(&key, &main[..16]);
        // Reuse an authenticated page to exercise WAL framing independently of encryption.
        let mut wal = vec![0; 32];
        wal[..4].copy_from_slice(&0x377f0682u32.to_be_bytes());
        wal[4..8].copy_from_slice(&3007000u32.to_be_bytes());
        wal[8..12].copy_from_slice(&(PAGE as u32).to_be_bytes());
        wal[16..24].fill(0x37);
        let mut sum = checksum(&wal[..24], [0, 0], true);
        wal[24..28].copy_from_slice(&sum[0].to_be_bytes());
        wal[28..32].copy_from_slice(&sum[1].to_be_bytes());
        let mut frame = vec![0; PAGE + 24];
        frame[..4].copy_from_slice(&1u32.to_be_bytes());
        frame[4..8].copy_from_slice(&1u32.to_be_bytes());
        frame[8..16].copy_from_slice(&wal[16..24]);
        frame[24..].copy_from_slice(&main);
        cipher.decrypt(&frame[24..], 1).unwrap();
        sum = checksum(&frame[..8], sum, true);
        sum = checksum(&frame[24..], sum, true);
        frame[16..20].copy_from_slice(&sum[0].to_be_bytes());
        frame[20..24].copy_from_slice(&sum[1].to_be_bytes());
        wal.extend_from_slice(&frame);
        assert_eq!(&*decrypt(&main, &wal, &key, PAGE * 4).unwrap(), &original);
        let mut stale = frame.clone();
        stale[8] ^= 1;
        wal.extend(stale);
        assert!(decrypt(&main, &wal, &key, PAGE * 4).is_ok());
        let dir = tempfile::tempdir().unwrap();
        let main_path = dir.path().join("encrypted.db");
        let wal_path = dir.path().join("encrypted.db-wal");
        let plain_path = dir.path().join("plain.db");
        std::fs::write(&main_path, &main).unwrap();
        std::fs::write(&wal_path, &wal).unwrap();
        decrypt_to(&main_path, Some(&wal_path), &plain_path, &key, PAGE * 4).unwrap();
        assert_eq!(std::fs::read(&plain_path).unwrap(), original);
        wal[32 + 100] ^= 1;
        assert!(decrypt(&main, &wal, &key, PAGE * 4).is_err());
        assert!(decrypt(&main, &[], &key, PAGE - 1).is_err());
    }
}

pub(super) fn decrypt_to(
    main: &std::path::Path,
    wal: Option<&std::path::Path>,
    target: &std::path::Path,
    key: &[u8; 32],
    cap: usize,
) -> Result<()> {
    use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
    let input = std::fs::File::open(main)?;
    let len = usize::try_from(input.metadata()?.len())?;
    let mut input = BufReader::with_capacity(PAGE * 8, input);
    ensure!(
        len > 0 && len.is_multiple_of(PAGE) && len <= cap,
        "invalid or over-budget Trae database"
    );
    let mut page = [0; PAGE];
    input.read_exact(&mut page)?;
    let cipher = Cipher::new(key, &page[..16]);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).read(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut output = BufWriter::with_capacity(PAGE * 8, options.open(target)?);
    output.write_all(&cipher.decrypt(&page, 1)?)?;
    for index in 1..len / PAGE {
        input.read_exact(&mut page)?;
        output.write_all(&cipher.decrypt(&page, u32::try_from(index + 1)?)?)?;
    }
    if let Some(wal) = wal {
        let wal = std::fs::File::open(wal)?;
        let len = usize::try_from(wal.metadata()?.len())?;
        let mut wal = BufReader::with_capacity(PAGE * 8, wal);
        ensure!(len <= cap, "Trae WAL exceeds source allowance");
        if len > 0 {
            ensure!(len >= 32, "incomplete Trae WAL header");
            let mut header = [0; 32];
            wal.read_exact(&mut header)?;
            let magic = be(&header[..4]);
            let little = magic == 0x377f0682;
            ensure!(
                (little || magic == 0x377f0683)
                    && be(&header[4..8]) == 3007000
                    && be(&header[8..12]) == PAGE as u32,
                "unsupported Trae WAL format"
            );
            let mut sum = checksum(&header[..24], [0, 0], little);
            ensure!(
                sum == [be(&header[24..28]), be(&header[28..32])],
                "Trae WAL header checksum failed"
            );
            let mut frame = [0; PAGE + 24];
            let mut committed = 0;
            let mut pages = 0;
            for index in 0..(len - 32) / (PAGE + 24) {
                wal.read_exact(&mut frame)?;
                if frame[8..16] != header[16..24] {
                    break;
                }
                let number = be(&frame[..4]);
                ensure!(
                    number > 0 && number as usize <= cap / PAGE,
                    "Trae WAL page exceeds source allowance"
                );
                sum = checksum(&frame[..8], sum, little);
                sum = checksum(&frame[24..], sum, little);
                ensure!(
                    sum == [be(&frame[16..20]), be(&frame[20..24])],
                    "Trae WAL frame checksum failed"
                );
                cipher.decrypt(&frame[24..], number)?;
                let commit = be(&frame[4..8]) as usize;
                if commit != 0 {
                    ensure!(
                        commit <= cap / PAGE,
                        "Trae WAL commit exceeds source allowance"
                    );
                    committed = index + 1;
                    pages = commit;
                }
            }
            wal.seek(SeekFrom::Start(32))?;
            for _ in 0..committed {
                wal.read_exact(&mut frame)?;
                let number = be(&frame[..4]);
                output.seek(SeekFrom::Start((u64::from(number) - 1) * PAGE as u64))?;
                output.write_all(&cipher.decrypt(&frame[24..], number)?)?;
            }
            if committed > 0 {
                output.flush()?;
                output.get_ref().set_len((pages * PAGE) as u64)?;
            }
        }
    }
    output.flush()?;
    output.get_ref().sync_all()?;
    Ok(())
}
pub(super) fn encrypt_to(
    source: &std::path::Path,
    target: &std::path::Path,
    key: &[u8; 32],
    cap: usize,
) -> Result<()> {
    use rand::RngCore;
    use std::io::{BufWriter, Read, Write};
    let mut input = std::fs::File::open(source)?;
    let len = usize::try_from(input.metadata()?.len())?;
    ensure!(
        len > 0 && len.is_multiple_of(PAGE) && len <= cap,
        "invalid Trae plaintext layout"
    );
    let mut salt = [0; 16];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    let cipher = Cipher::new(key, &salt);
    #[cfg(not(target_os = "macos"))]
    let aes = Aes256::new(GenericArray::from_slice(key));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut output = BufWriter::with_capacity(1024 * 1024, options.open(target)?);
    let mut plain = Zeroizing::new([0; PAGE]);
    for index in 0..len / PAGE {
        input.read_exact(&mut *plain)?;
        if index == 0 {
            ensure!(
                plain[20] == RESERVE as u8 && plain[16..18] == [0x10, 0],
                "unsupported Trae plaintext profile"
            );
        }
        let number = u32::try_from(index + 1)?;
        let start = if number == 1 { 16 } else { 0 };
        let mut page = [0; PAGE];
        if number == 1 {
            page[..16].copy_from_slice(&salt);
        }
        let mut previous = [0; 16];
        rand::rngs::OsRng.fill_bytes(&mut previous);
        page[BODY_END..BODY_END + 16].copy_from_slice(&previous);
        #[cfg(target_os = "macos")]
        system_cbc(
            0,
            key,
            &previous,
            &plain[start..BODY_END],
            &mut page[start..BODY_END],
        )?;
        #[cfg(not(target_os = "macos"))]
        for (src, dst) in plain[start..BODY_END]
            .chunks_exact(16)
            .zip(page[start..BODY_END].chunks_exact_mut(16))
        {
            let mut block = GenericArray::clone_from_slice(src);
            for i in 0..16 {
                block[i] ^= previous[i];
            }
            aes.encrypt_block(&mut block);
            dst.copy_from_slice(&block);
            previous.copy_from_slice(&block);
        }
        let tag = cipher.authentication_tag(&page[start..BODY_END + 16], number);
        page[BODY_END + 16..].copy_from_slice(&tag);
        output.write_all(&page)?;
    }
    output.flush()?;
    output.get_ref().sync_all()?;
    Ok(())
}
