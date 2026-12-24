//! PostgreSQL startup authentication (`SCRAM-SHA-256` and cleartext) (`ADR-0110`).

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::scram::{ScramChallenge, ScramVerifier, constant_time_eq};
use crate::wire::{
    ClientStream, MAX_STARTUP_MESSAGE_LEN, try_read_message_poll, write_auth_cleartext,
    write_auth_sasl, write_auth_sasl_continue, write_auth_sasl_final, write_fatal,
};
use crate::{AuthConfig, AuthMethod};

use super::session::DEFAULT_FRAME_AND_WRITE_TIMEOUT;

// Network auth deadline sits outside the deterministic engine core (ADR-0011).
#[allow(clippy::disallowed_methods)]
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
            let now = Instant::now();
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

fn fail_auth(stream: &mut ClientStream, client_user: &str) -> io::Result<bool> {
    eprintln!("rizzdb-server event=auth_failed user={client_user:?}");
    write_fatal(
        stream,
        "28P01",
        &format!("password authentication failed for user \"{client_user}\""),
    )?;
    stream.flush()?;
    Ok(false)
}

pub(super) fn authenticate(
    stream: &mut ClientStream,
    auth: &AuthConfig,
    scram_verifier: Option<&ScramVerifier>,
    tls_cert_hash: Option<&[u8]>,
    startup_params: &[(String, String)],
    shutdown: &AtomicBool,
    deadline: Option<Instant>,
) -> io::Result<bool> {
    let client_user = startup_params
        .iter()
        .find(|(k, _)| k == "user")
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    let user_ok = auth
        .user
        .as_deref()
        .is_none_or(|expected| constant_time_eq(client_user.as_bytes(), expected.as_bytes()));

    match auth.method {
        AuthMethod::ScramSha256 => {
            let Some(verifier) = scram_verifier else {
                return fail_auth(stream, client_user);
            };
            let active_cert_hash = if stream.is_tls() { tls_cert_hash } else { None };
            if active_cert_hash.is_some() {
                write_auth_sasl(stream, &["SCRAM-SHA-256-PLUS", "SCRAM-SHA-256"])?;
            } else {
                write_auth_sasl(stream, &["SCRAM-SHA-256"])?;
            }
            stream.flush()?;

            let Some((tag, body)) = read_auth_message(stream, shutdown, deadline)? else {
                return Ok(false);
            };
            if tag != b'p' {
                write_fatal(stream, "08P01", "expected SASL initial response")?;
                stream.flush()?;
                return Ok(false);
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
                return Ok(false);
            };
            if tag != b'p' {
                write_fatal(stream, "08P01", "expected SASL response")?;
                stream.flush()?;
                return Ok(false);
            }
            let Some(server_final) = challenge.verify_client_final(&body, verifier) else {
                return fail_auth(stream, client_user);
            };
            write_auth_sasl_final(stream, server_final.as_bytes())?;
            Ok(true)
        }
        AuthMethod::Cleartext => {
            write_auth_cleartext(stream)?;
            stream.flush()?;

            let Some((tag, body)) = read_auth_message(stream, shutdown, deadline)? else {
                return Ok(false);
            };
            if tag != b'p' {
                write_fatal(stream, "08P01", "expected password message")?;
                stream.flush()?;
                return Ok(false);
            }
            let end = body.iter().position(|&b| b == 0).unwrap_or(body.len());
            let pw = &body[..end];
            let pw_ok = constant_time_eq(pw, auth.password.as_bytes());
            if user_ok & pw_ok {
                return Ok(true);
            }
            fail_auth(stream, client_user)
        }
    }
}
