//! PostgreSQL startup authentication (`SCRAM-SHA-256` and cleartext) (`ADR-0110`).

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::scram::{ScramChallenge, constant_time_eq, sha256};
use crate::wire::{
    ClientStream, MAX_STARTUP_MESSAGE_LEN, try_read_message_poll, write_auth_cleartext,
    write_auth_sasl, write_auth_sasl_continue, write_auth_sasl_final, write_fatal,
};
use crate::{PrincipalMode, RuntimeAuth};

use super::session::DEFAULT_FRAME_AND_WRITE_TIMEOUT;

fn read_auth_message(
    stream: &mut ClientStream,
    shutdown: &AtomicBool,
    deadline: Option<Instant>,
) -> io::Result<Option<(u8, Vec<u8>)>> {
    loop {
        if shutdown.load(Ordering::Acquire) {
            return Ok(None);
        }
        let remaining = if let Some(d) = deadline {
            let now = crate::clock::now();
            if now >= d {
                return Ok(None);
            }
            d.saturating_duration_since(now)
        } else {
            DEFAULT_FRAME_AND_WRITE_TIMEOUT
        };
        match try_read_message_poll(
            stream,
            shutdown,
            None,
            deadline,
            MAX_STARTUP_MESSAGE_LEN,
            remaining,
        ) {
            Ok(None) => continue,
            Ok(Some(msg)) => return Ok(Some(msg)),
            Err(_) => return Ok(None),
        }
    }
}

fn fail_auth(stream: &mut ClientStream, client_user: &str) -> io::Result<Option<PrincipalMode>> {
    eprintln!("rizzdb-server event=auth_failed user={client_user:?}");
    write_fatal(
        stream,
        "28P01",
        &format!("password authentication failed for user \"{client_user}\""),
    )?;
    stream.flush()?;
    Ok(None)
}

pub(super) fn authenticate(
    stream: &mut ClientStream,
    auth: &RuntimeAuth,
    tls_cert_hash: Option<&[u8]>,
    startup_params: &[(String, String)],
    shutdown: &AtomicBool,
    deadline: Option<Instant>,
) -> io::Result<Option<PrincipalMode>> {
    let client_user = startup_params
        .iter()
        .find(|(k, _)| k == "user")
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    let client_user_digest = sha256(client_user.as_bytes());

    match auth {
        RuntimeAuth::ScramSha256 { principals } => {
            // Scan all configured principals without short-circuiting so username lookup performs
            // the same constant-time SHA-256 digest comparisons regardless of which principal
            // matches or whether the username is unknown (`ADR-0105`, `docs/internals/server-and-security.md`).
            let mut matched_idx: Option<usize> = None;
            for (idx, p) in principals.iter().enumerate() {
                let u_ok = p
                    .user_digest
                    .as_ref()
                    .is_none_or(|expected| constant_time_eq(&client_user_digest, expected));
                if u_ok && matched_idx.is_none() {
                    matched_idx = Some(idx);
                }
            }
            let (target, user_ok) = match matched_idx {
                Some(idx) => (&principals[idx], true),
                None => (&principals[0], false),
            };
            let verifier = &target.verifier;

            let active_cert_hash = if stream.is_tls() { tls_cert_hash } else { None };
            if active_cert_hash.is_some() {
                write_auth_sasl(stream, &["SCRAM-SHA-256-PLUS", "SCRAM-SHA-256"])?;
            } else {
                write_auth_sasl(stream, &["SCRAM-SHA-256"])?;
            }
            stream.flush()?;

            let Some((tag, body)) = read_auth_message(stream, shutdown, deadline)? else {
                return Ok(None);
            };
            if tag != b'p' {
                write_fatal(stream, "08P01", "expected SASL initial response")?;
                stream.flush()?;
                return Ok(None);
            }
            let Some(challenge) = ScramChallenge::from_initial_response(
                &body,
                verifier,
                client_user,
                user_ok,
                active_cert_hash,
            ) else {
                return fail_auth(stream, client_user);
            };
            write_auth_sasl_continue(stream, challenge.server_first_message().as_bytes())?;
            stream.flush()?;

            let Some((tag, body)) = read_auth_message(stream, shutdown, deadline)? else {
                return Ok(None);
            };
            if tag != b'p' {
                write_fatal(stream, "08P01", "expected SASL response")?;
                stream.flush()?;
                return Ok(None);
            }
            let Some(server_final) = challenge.verify_client_final(&body, verifier) else {
                return fail_auth(stream, client_user);
            };
            write_auth_sasl_final(stream, server_final.as_bytes())?;
            Ok(Some(target.mode))
        }
        RuntimeAuth::Cleartext { principals } => {
            write_auth_cleartext(stream)?;
            stream.flush()?;

            let Some((tag, body)) = read_auth_message(stream, shutdown, deadline)? else {
                return Ok(None);
            };
            if tag != b'p' {
                write_fatal(stream, "08P01", "expected password message")?;
                stream.flush()?;
                return Ok(None);
            }
            let end = body.iter().position(|&b| b == 0).unwrap_or(body.len());
            let pw = &body[..end];
            let client_pw_digest = sha256(pw);
            let mut matched_mode: Option<PrincipalMode> = None;
            for p in principals {
                let u_ok = p
                    .user_digest
                    .as_ref()
                    .is_none_or(|expected| constant_time_eq(&client_user_digest, expected));
                let p_ok = constant_time_eq(&client_pw_digest, &p.password_digest);
                if (u_ok & p_ok) && matched_mode.is_none() {
                    matched_mode = Some(p.mode);
                }
            }
            if let Some(mode) = matched_mode {
                return Ok(Some(mode));
            }
            fail_auth(stream, client_user)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AuthConfig, AuthMethod};

    fn cleartext_msg(password: &[u8]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(5 + password.len() + 1);
        buf.push(b'p');
        let len = i32::try_from(4 + password.len() + 1).expect("len fits i32");
        buf.extend_from_slice(&len.to_be_bytes());
        buf.extend_from_slice(password);
        buf.push(0);
        buf
    }

    #[test]
    fn cleartext_auth_compares_prehashed_digests_and_distinguishes_principals() {
        let auth = RuntimeAuth::from_configs(
            AuthConfig {
                user: Some("alice".to_owned()),
                password: "correct-horse-battery-staple".to_owned(),
                method: AuthMethod::Cleartext,
            },
            Some(AuthConfig {
                user: Some("reader".to_owned()),
                password: "readonly-secret-pw".to_owned(),
                method: AuthMethod::Cleartext,
            }),
        );
        let shutdown = AtomicBool::new(false);

        let mut ok_rw = ClientStream::memory(cleartext_msg(b"correct-horse-battery-staple"));
        let rw = authenticate(
            &mut ok_rw,
            &auth,
            None,
            &[("user".to_owned(), "alice".to_owned())],
            &shutdown,
            None,
        )
        .unwrap();
        assert_eq!(rw, Some(PrincipalMode::ReadWrite));

        let mut ok_ro = ClientStream::memory(cleartext_msg(b"readonly-secret-pw"));
        let ro = authenticate(
            &mut ok_ro,
            &auth,
            None,
            &[("user".to_owned(), "reader".to_owned())],
            &shutdown,
            None,
        )
        .unwrap();
        assert_eq!(ro, Some(PrincipalMode::ReadOnly));

        let mut swapped_pw = ClientStream::memory(cleartext_msg(b"readonly-secret-pw"));
        let bad_swap = authenticate(
            &mut swapped_pw,
            &auth,
            None,
            &[("user".to_owned(), "alice".to_owned())],
            &shutdown,
            None,
        )
        .unwrap();
        assert_eq!(bad_swap, None);

        let mut bad_user_stream =
            ClientStream::memory(cleartext_msg(b"correct-horse-battery-staple"));
        let bad_user = authenticate(
            &mut bad_user_stream,
            &auth,
            None,
            &[("user".to_owned(), "al".to_owned())],
            &shutdown,
            None,
        )
        .unwrap();
        assert_eq!(bad_user, None);
    }
}
