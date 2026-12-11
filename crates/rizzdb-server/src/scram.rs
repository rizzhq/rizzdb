//! Pure-Rust RFC 5802 / RFC 7677 PostgreSQL `SCRAM-SHA-256` challenge-response authentication
//! and OS-entropy CSPRNG helpers for connection cancel keys and SCRAM nonces/salts.

use rand::TryRng as _;

/// Standard PostgreSQL `SCRAM-SHA-256` PBKDF2 iteration count.
pub(crate) const SCRAM_ITERATIONS: u32 = 4096;

/// Constant-time byte-slice comparison iterating across `max(a.len(), b.len())` bytes so timing
/// does not leak secret length or prefix matches.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

/// Fills `buf` with cryptographically secure random bytes from the OS CSPRNG.
///
/// Server network security (cancel keys, SCRAM salts/nonces) sits outside the deterministic
/// engine core (ADR-0011).
#[allow(clippy::disallowed_methods)]
pub(crate) fn fill_csprng(buf: &mut [u8]) {
    let mut sys = rand::rngs::SysRng;
    sys.try_fill_bytes(buf)
        .expect("OS CSPRNG unavailable for rizzdb-server");
}

/// Generates a cryptographically random non-zero 32-bit PostgreSQL cancel secret key.
pub(crate) fn random_cancel_key() -> u32 {
    loop {
        let mut bytes = [0u8; 4];
        fill_csprng(&mut bytes);
        let key = u32::from_be_bytes(bytes);
        if key != 0 {
            return key;
        }
    }
}

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

#[derive(Clone)]
struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    const fn new() -> Self {
        Self {
            h: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress(h: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (slot, chunk) in w[..16].iter_mut().zip(block.as_chunks::<4>().0.iter()) {
            *slot = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for (&ki, &wi) in SHA256_K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(ki)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.h, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            Self::compress(&mut self.h, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.h, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.h, &block);

        let mut out = [0u8; 32];
        for (i, word) in self.h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

/// Pure-Rust FIPS 180-4 SHA-256.
pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize()
}

fn hmac_contexts(key: &[u8]) -> (Sha256, Sha256) {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha256(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0u8; 64];
    let mut opad = [0u8; 64];
    for i in 0..64 {
        ipad[i] = k_block[i] ^ 0x36;
        opad[i] = k_block[i] ^ 0x5c;
    }
    let mut inner = Sha256::new();
    inner.update(&ipad);
    let mut outer = Sha256::new();
    outer.update(&opad);
    (inner, outer)
}

/// RFC 2104 HMAC-SHA-256.
pub(crate) fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let (mut inner, mut outer) = hmac_contexts(key);
    inner.update(data);
    let digest = inner.finalize();
    outer.update(&digest);
    outer.finalize()
}

/// RFC 2898 PBKDF2-HMAC-SHA-256 producing 32 bytes (one block, `INT(1)`).
pub(crate) fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let (inner_base, outer_base) = hmac_contexts(password);

    let mut inner = inner_base.clone();
    inner.update(salt);
    inner.update(&1_u32.to_be_bytes());
    let mut outer = outer_base.clone();
    outer.update(&inner.finalize());
    let mut u = outer.finalize();
    let mut out = u;

    for _ in 1..iterations {
        let mut inner = inner_base.clone();
        inner.update(&u);
        let mut outer = outer_base.clone();
        outer.update(&inner.finalize());
        u = outer.finalize();
        for (dst, src) in out.iter_mut().zip(u.iter()) {
            *dst ^= *src;
        }
    }
    out
}

/// Standard RFC 4648 Base64 encoder with `=` padding.
pub(crate) fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Strict RFC 4648 Base64 decoder.
pub(crate) fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let val = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(b - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (idx, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let last = idx + 1 == bytes.len() / 4;
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        match (chunk[2], chunk[3]) {
            (b'=', b'=') if last => {
                out.push(((a << 2) | (b >> 4)) as u8);
            }
            (c_byte, b'=') if last => {
                let c = val(c_byte)?;
                out.push(((a << 2) | (b >> 4)) as u8);
                out.push((((b & 0x0f) << 4) | (c >> 2)) as u8);
            }
            (c_byte, d_byte) => {
                let c = val(c_byte)?;
                let d = val(d_byte)?;
                out.push(((a << 2) | (b >> 4)) as u8);
                out.push((((b & 0x0f) << 4) | (c >> 2)) as u8);
                out.push((((c & 0x03) << 6) | d) as u8);
            }
        }
    }
    Some(out)
}

/// Parsed `SASLInitialResponse` client-first state held between `AuthenticationSASLContinue`
/// and `SASLResponse`.
pub(crate) struct ScramChallenge {
    gs2_header: String,
    client_first_bare: String,
    server_first: String,
    full_nonce: String,
    salt: Vec<u8>,
    iterations: u32,
}

impl ScramChallenge {
    /// Parses a PostgreSQL `SASLInitialResponse` body (`<mechanism>\0<i32 len><client-first>`)
    /// and generates a fresh CSPRNG salt and server nonce.
    pub(crate) fn from_initial_response(body: &[u8]) -> Option<Self> {
        let mut salt = [0u8; 16];
        let mut server_nonce_raw = [0u8; 18];
        fill_csprng(&mut salt);
        fill_csprng(&mut server_nonce_raw);
        let server_nonce = base64_encode(&server_nonce_raw);
        Self::from_initial_response_with(body, &salt, &server_nonce, SCRAM_ITERATIONS)
    }

    fn from_initial_response_with(
        body: &[u8],
        salt: &[u8],
        server_nonce: &str,
        iterations: u32,
    ) -> Option<Self> {
        let nul = body.iter().position(|&b| b == 0)?;
        let mechanism = std::str::from_utf8(&body[..nul]).ok()?;
        if mechanism != "SCRAM-SHA-256" {
            return None;
        }
        let rest = body.get(nul + 1..)?;
        if rest.len() < 4 {
            return None;
        }
        let msg_len = i32::from_be_bytes(rest[..4].try_into().ok()?);
        if msg_len <= 0 {
            return None;
        }
        let msg_len = usize::try_from(msg_len).ok()?;
        let msg_bytes = rest.get(4..4 + msg_len)?;
        if rest.len() != 4 + msg_len {
            return None;
        }
        let client_first = std::str::from_utf8(msg_bytes).ok()?;
        Self::from_client_first(client_first, salt, server_nonce, iterations)
    }

    fn from_client_first(
        client_first: &str,
        salt: &[u8],
        server_nonce: &str,
        iterations: u32,
    ) -> Option<Self> {
        // GS2 header: `<flag>,<authzid>,` — only `n` or `y` are valid without channel binding.
        let mut commas = client_first.match_indices(',');
        let (c1, _) = commas.next()?;
        let (c2, _) = commas.next()?;
        let gs2_flag = &client_first[..c1];
        if gs2_flag != "n" && gs2_flag != "y" {
            return None;
        }
        let gs2_header = client_first[..=c2].to_owned();
        let client_first_bare = client_first[c2 + 1..].to_owned();

        // Extract `r=<client-nonce>` from client-first-message-bare.
        let mut client_nonce: Option<&str> = None;
        for attr in client_first_bare.split(',') {
            if let Some(nonce) = attr.strip_prefix("r=") {
                if nonce.is_empty()
                    || !nonce
                        .bytes()
                        .all(|b| (0x21..=0x7e).contains(&b) && b != b',')
                {
                    return None;
                }
                client_nonce = Some(nonce);
            }
        }
        let client_nonce = client_nonce?;
        let full_nonce = format!("{client_nonce}{server_nonce}");
        let salt_b64 = base64_encode(salt);
        let server_first = format!("r={full_nonce},s={salt_b64},i={iterations}");
        Some(Self {
            gs2_header,
            client_first_bare,
            server_first,
            full_nonce,
            salt: salt.to_vec(),
            iterations,
        })
    }

    /// The `server-first-message` payload sent inside `AuthenticationSASLContinue`.
    pub(crate) fn server_first_message(&self) -> &str {
        &self.server_first
    }

    /// Verifies the client's `SASLResponse` (`client-final-message`) against `password` and
    /// `user_ok`, returning `Some(server_final_message)` (`v=...`) on success.
    pub(crate) fn verify_client_final(
        &self,
        body: &[u8],
        password: &str,
        user_ok: bool,
    ) -> Option<String> {
        let client_final = std::str::from_utf8(body).ok()?;
        let (without_proof, proof_b64) = client_final.rsplit_once(",p=")?;
        let client_proof = base64_decode(proof_b64)?;
        if client_proof.len() != 32 {
            return None;
        }
        let expected_c = base64_encode(self.gs2_header.as_bytes());
        let mut c_val: Option<&str> = None;
        let mut r_val: Option<&str> = None;
        for attr in without_proof.split(',') {
            if let Some(v) = attr.strip_prefix("c=") {
                c_val = Some(v);
            } else if let Some(v) = attr.strip_prefix("r=") {
                r_val = Some(v);
            }
        }
        if c_val != Some(expected_c.as_str()) || r_val != Some(self.full_nonce.as_str()) {
            return None;
        }

        let auth_message = format!(
            "{},{},{}",
            self.client_first_bare, self.server_first, without_proof
        );
        let salted_password = pbkdf2_hmac_sha256(password.as_bytes(), &self.salt, self.iterations);
        let client_key = hmac_sha256(&salted_password, b"Client Key");
        let stored_key = sha256(&client_key);
        let client_sig = hmac_sha256(&stored_key, auth_message.as_bytes());
        let mut expected_proof = [0u8; 32];
        for i in 0..32 {
            expected_proof[i] = client_key[i] ^ client_sig[i];
        }
        if !(user_ok & constant_time_eq(&client_proof, &expected_proof)) {
            return None;
        }
        let server_key = hmac_sha256(&salted_password, b"Server Key");
        let server_sig = hmac_sha256(&server_key, auth_message.as_bytes());
        Some(format!("v={}", base64_encode(&server_sig)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc7677_scram_sha256_vector() {
        // RFC 7677 Section 3 official SCRAM-SHA-256 test vector.
        let salt = base64_decode("W22ZaJ0SNY7soEsUEjb6gQ==").expect("valid salt");
        let client_first = "n,,n=user,r=rOprNGfwEbeRWgbNEkqO";
        let server_nonce = "%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
        let challenge =
            ScramChallenge::from_client_first(client_first, &salt, server_nonce, 4096).expect("ok");
        assert_eq!(
            challenge.server_first_message(),
            "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096"
        );
        let client_final =
            b"c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=";
        let server_final = challenge
            .verify_client_final(client_final, "pencil", true)
            .expect("RFC 7677 vector must authenticate");
        assert_eq!(
            server_final,
            "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4="
        );
        // Wrong password or wrong username must fail.
        assert!(
            challenge
                .verify_client_final(client_final, "wrong", true)
                .is_none()
        );
        assert!(
            challenge
                .verify_client_final(client_final, "pencil", false)
                .is_none()
        );
    }

    #[test]
    fn random_cancel_keys_are_nonzero_and_unpredictable() {
        let keys: Vec<u32> = (0..32).map(|_| random_cancel_key()).collect();
        assert!(keys.iter().all(|&k| k != 0));
        let unique: std::collections::HashSet<u32> = keys.iter().copied().collect();
        assert!(unique.len() >= 30, "keys should be random: {keys:?}");
    }
}
