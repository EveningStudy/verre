//! Web Push to paired phones (RFC 8030 delivery, RFC 8291 encryption, RFC 8292 VAPID).
//!
//! Messages travel through the browser vendor's push service (Google, Apple, Mozilla or
//! Microsoft). They are encrypted for the subscribing browser, so the service sees only when a
//! message was sent and how large it is. A device receives pushes only after it opts in, and
//! never while it has Verre on screen.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::sync::mpsc;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::{
    aead, agreement, hkdf,
    rand::{SecureRandom, SystemRandom},
    signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING},
};
use serde::{Deserialize, Serialize};
use verre_agent_api::Result;
use verre_proto::{
    rpc::{NotificationMode, PushLabels, PushStatus, PushSubscribeParams},
    ThreadStatus, ThreadSummary,
};

use crate::{bad_request, internal, now, Core};

/// Push services of the browsers that support Web Push. Accepting only these keeps a paired
/// device from making the host post to arbitrary addresses.
const PUSH_SERVICES: &[&str] = &[
    "fcm.googleapis.com",
    "push.apple.com",
    "push.services.mozilla.com",
    "notify.windows.com",
];
const CONTACT: &str = "https://github.com/EveningStudy/verre";
const RECORD_SIZE: u32 = 4096;
/** Keeps a subscription small enough to store and every message under one record. */
const LABEL_BYTES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PushSubscription {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    #[serde(default)]
    pub labels: PushLabels,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PushKind {
    Finished,
    NeedsInput,
    Failed,
}

struct Job {
    device: String,
    subscription: PushSubscription,
    title: String,
    body: String,
    thread_id: Option<String>,
    urgent: bool,
}

pub(crate) struct PushState {
    /// The last status each live thread reported, so a push goes out on a change and not on
    /// every summary update.
    seen: Mutex<HashMap<String, (ThreadStatus, Option<String>)>>,
    errors: Mutex<HashMap<String, String>>,
    jobs: mpsc::Sender<Job>,
    queue: tokio::sync::Mutex<mpsc::Receiver<Job>>,
}

impl Default for PushState {
    fn default() -> Self {
        let (jobs, queue) = mpsc::channel(64);
        Self {
            seen: Mutex::default(),
            errors: Mutex::default(),
            jobs,
            queue: tokio::sync::Mutex::new(queue),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Payload<'a> {
    title: &'a str,
    body: &'a str,
    thread_id: Option<&'a str>,
}

/// Which push a live thread's new summary calls for, given what it reported before.
fn transition(
    before: Option<&(ThreadStatus, Option<String>)>,
    after: &ThreadSummary,
) -> Option<PushKind> {
    let (status, failure) = before?;
    if after.status == ThreadStatus::AwaitingInput && *status != ThreadStatus::AwaitingInput {
        return Some(PushKind::NeedsInput);
    }
    if after.status == ThreadStatus::Error
        && after.unseen_failure_id.is_some()
        && after.unseen_failure_id != *failure
    {
        return Some(PushKind::Failed);
    }
    None
}

pub(crate) fn allowed_endpoint(endpoint: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(endpoint) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && PUSH_SERVICES
            .iter()
            .any(|service| host == *service || host.ends_with(&format!(".{service}")))
}

fn audience(endpoint: &str) -> Result<String> {
    let url = reqwest::Url::parse(endpoint).map_err(internal)?;
    let host = url
        .host_str()
        .ok_or_else(|| internal("push endpoint has no host"))?;
    Ok(match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    })
}

struct Len(usize);

impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn hkdf(salt: &[u8], ikm: &[u8], info: &[&[u8]], len: usize) -> Result<Vec<u8>> {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(ikm);
    let mut out = vec![0; len];
    prk.expand(info, Len(len))
        .and_then(|okm| okm.fill(&mut out))
        .map_err(|_| internal("HKDF failed"))?;
    Ok(out)
}

/// The `aes128gcm` body for one record, from the ECDH secret onward (RFC 8291 section 3.4).
fn seal(
    ecdh_secret: &[u8],
    auth_secret: &[u8],
    ua_public: &[u8],
    as_public: &[u8],
    salt: &[u8; 16],
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    let key_info = [b"WebPush: info\0".as_slice(), ua_public, as_public].concat();
    let ikm = hkdf(auth_secret, ecdh_secret, &[&key_info], 32)?;
    let cek = hkdf(salt, &ikm, &[b"Content-Encoding: aes128gcm\0"], 16)?;
    let nonce = hkdf(salt, &ikm, &[b"Content-Encoding: nonce\0"], 12)?;
    let key = aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::AES_128_GCM, &cek).map_err(|_| internal("AES key"))?,
    );
    let mut record = [plaintext, &[2]].concat();
    if record.len() + 16 > RECORD_SIZE as usize {
        return Err(internal("push payload too large"));
    }
    key.seal_in_place_append_tag(
        aead::Nonce::try_assume_unique_for_key(&nonce).map_err(|_| internal("nonce"))?,
        aead::Aad::empty(),
        &mut record,
    )
    .map_err(|_| internal("AES-GCM failed"))?;
    let mut body = Vec::with_capacity(16 + 4 + 1 + as_public.len() + record.len());
    body.extend_from_slice(salt);
    body.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    body.push(as_public.len() as u8);
    body.extend_from_slice(as_public);
    body.extend_from_slice(&record);
    Ok(body)
}

fn encrypt(subscription: &PushSubscription, plaintext: &[u8]) -> Result<Vec<u8>> {
    let rng = SystemRandom::new();
    let ua_public = B64
        .decode(subscription.p256dh.trim_end_matches('='))
        .map_err(|_| bad_request("Invalid push key"))?;
    let auth = B64
        .decode(subscription.auth.trim_end_matches('='))
        .map_err(|_| bad_request("Invalid push secret"))?;
    let private = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng)
        .map_err(|_| internal("push key generation failed"))?;
    let as_public = private
        .compute_public_key()
        .map_err(|_| internal("push key generation failed"))?
        .as_ref()
        .to_vec();
    let mut salt = [0; 16];
    rng.fill(&mut salt).map_err(|_| internal("random"))?;
    let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, &ua_public);
    let secret = agreement::agree_ephemeral(private, &peer, |secret| secret.to_vec())
        .map_err(|_| bad_request("Invalid push key"))?;
    seal(&secret, &auth, &ua_public, &as_public, &salt, plaintext)
}

fn vapid(key: &EcdsaKeyPair, endpoint: &str) -> Result<String> {
    let header = B64.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
    let claims = B64.encode(
        serde_json::json!({
            "aud": audience(endpoint)?,
            "exp": now() / 1000 + 12 * 3600,
            "sub": CONTACT,
        })
        .to_string(),
    );
    let unsigned = format!("{header}.{claims}");
    let signature = key
        .sign(&SystemRandom::new(), unsigned.as_bytes())
        .map_err(|_| internal("VAPID signing failed"))?;
    Ok(format!(
        "vapid t={unsigned}.{}, k={}",
        B64.encode(signature.as_ref()),
        B64.encode(key.public_key().as_ref())
    ))
}

impl Core {
    fn push_key(&self) -> Result<EcdsaKeyPair> {
        let rng = SystemRandom::new();
        let stored = self.home.read_state(|state| state.push_key.clone());
        let pkcs8 = match stored.and_then(|key| B64.decode(key).ok()) {
            Some(pkcs8) => pkcs8,
            None => {
                let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
                    .map_err(|_| internal("push key generation failed"))?
                    .as_ref()
                    .to_vec();
                let encoded = B64.encode(&pkcs8);
                self.home
                    .change_state(|state| state.push_key.get_or_insert(encoded).clone())
                    .and_then(|key| B64.decode(key).map_err(internal))?
            }
        };
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &rng)
            .map_err(|_| internal("stored push key is invalid"))
    }

    pub(crate) fn push_status(&self, device: &str, available: bool) -> Result<PushStatus> {
        if !available {
            return Ok(PushStatus::default());
        }
        let key = self.push_key()?;
        Ok(PushStatus {
            available,
            public_key: Some(B64.encode(key.public_key().as_ref())),
            subscribed: self.home.read_state(|state| {
                state
                    .devices
                    .get(device)
                    .is_some_and(|device| device.push.is_some())
            }),
        })
    }

    pub(crate) async fn push_worker(self: Arc<Self>) {
        let mut queue = self.push.queue.lock().await;
        while let Some(job) = queue.recv().await {
            self.deliver(&job).await;
        }
    }

    fn enqueue(&self, job: Job) {
        let _ = self.push.jobs.try_send(job);
    }

    pub(crate) fn push_subscribe(
        &self,
        device: &str,
        params: PushSubscribeParams,
    ) -> Result<PushStatus> {
        if !allowed_endpoint(&params.endpoint) || params.endpoint.len() > 2048 {
            return Err(bad_request("This push service is not supported"));
        }
        let decoded = |text: &str| B64.decode(text.trim_end_matches('=')).ok();
        if decoded(&params.p256dh).is_none_or(|key| key.len() != 65)
            || decoded(&params.auth).is_none_or(|secret| secret.len() != 16)
        {
            return Err(bad_request("Invalid push key"));
        }
        let labels = &params.labels;
        if [
            &labels.finished,
            &labels.needs_input,
            &labels.failed,
            &labels.enabled,
        ]
        .iter()
        .any(|label| label.len() > LABEL_BYTES)
        {
            return Err(bad_request("Push labels are too long"));
        }
        let subscription = PushSubscription {
            endpoint: params.endpoint,
            p256dh: params.p256dh,
            auth: params.auth,
            labels: params.labels,
        };
        encrypt(&subscription, b"{}")?;
        let first = self.home.change_state(|state| {
            let Some(entry) = state.devices.get_mut(device) else {
                return Err(bad_request("Unknown device"));
            };
            let first = entry
                .push
                .as_ref()
                .is_none_or(|old| old.endpoint != subscription.endpoint);
            entry.push = Some(subscription.clone());
            Ok(first)
        })??;
        if first {
            self.enqueue(Job {
                device: device.to_owned(),
                body: subscription.labels.enabled.clone(),
                subscription,
                title: "Verre".into(),
                thread_id: None,
                urgent: false,
            });
        }
        self.push_status(device, true)
    }

    pub(crate) fn push_unsubscribe(&self, device: &str) -> Result<PushStatus> {
        self.home.change_state(|state| {
            if let Some(entry) = state.devices.get_mut(device) {
                entry.push = None;
            }
        })?;
        self.push_status(device, true)
    }

    /// Called with every summary a live thread publishes.
    pub(crate) fn push_thread_changed(&self, thread: &ThreadSummary) {
        let kind = {
            let mut seen = self.push.seen.lock().unwrap();
            let kind = transition(seen.get(&thread.id), thread);
            if thread.live {
                seen.insert(
                    thread.id.clone(),
                    (thread.status, thread.unseen_failure_id.clone()),
                );
            } else {
                seen.remove(&thread.id);
            }
            kind
        };
        if let Some(kind) = kind {
            self.push_thread(thread, kind);
        }
    }

    pub(crate) fn push_thread(&self, thread: &ThreadSummary, kind: PushKind) {
        let settings = self.home.settings().notifications;
        let enabled = match kind {
            PushKind::Finished => settings.on_complete,
            PushKind::NeedsInput => settings.on_input,
            PushKind::Failed => settings.on_error,
        };
        let thread = self.overlay(thread.clone());
        if !enabled
            || !matches!(
                settings.mode,
                NotificationMode::Notifications | NotificationMode::NotificationsAndSound
            )
            || thread.parent.is_some()
            || thread.archived
        {
            return;
        }
        let targets: Vec<_> = self.home.read_state(|state| {
            state
                .devices
                .iter()
                .filter_map(|(id, device)| Some((id.clone(), device.push.clone()?)))
                .collect()
        });
        for (device, subscription) in targets {
            if self.presence.device_visible(&device) {
                continue;
            }
            let labels = &subscription.labels;
            let body = match kind {
                PushKind::Finished => &labels.finished,
                PushKind::NeedsInput => &labels.needs_input,
                PushKind::Failed => &labels.failed,
            };
            self.enqueue(Job {
                device,
                body: format!("{body} · {}", crate::hostname()),
                subscription,
                title: thread.title.chars().take(120).collect(),
                thread_id: Some(thread.id.clone()),
                urgent: kind == PushKind::NeedsInput,
            });
        }
    }

    async fn deliver(&self, job: &Job) {
        let device = job.device.as_str();
        let subscription = &job.subscription;
        let current = self.home.read_state(|state| {
            state
                .devices
                .get(device)
                .is_some_and(|entry| entry.push.as_ref() == Some(subscription))
        });
        if !current {
            return;
        }
        let result = self
            .send_push(
                subscription,
                &job.title,
                &job.body,
                job.thread_id.as_deref(),
                job.urgent,
            )
            .await;
        let outcome = match result {
            Ok(status) if status.is_success() => None,
            Ok(status) if matches!(status.as_u16(), 404 | 410) => {
                let _ = self.home.change_state(|state| {
                    if let Some(entry) = state.devices.get_mut(device) {
                        if entry.push.as_ref() == Some(subscription) {
                            entry.push = None;
                        }
                    }
                });
                Some(format!("Push subscription for {device} expired"))
            }
            Ok(status) => Some(format!("Push to {device} was refused ({status})")),
            Err(error) => Some(format!("Push to {device} failed: {error}")),
        };
        let mut errors = self.push.errors.lock().unwrap();
        match outcome {
            None => {
                errors.remove(device);
            }
            Some(message) => {
                if errors.get(device) != Some(&message) {
                    self.home.log(&message);
                    errors.insert(device.to_owned(), message);
                }
            }
        }
    }

    async fn send_push(
        &self,
        subscription: &PushSubscription,
        title: &str,
        body: &str,
        thread_id: Option<&str>,
        urgent: bool,
    ) -> Result<reqwest::StatusCode> {
        let payload = serde_json::to_vec(&Payload {
            title,
            body,
            thread_id,
        })
        .map_err(internal)?;
        let encrypted = encrypt(subscription, &payload)?;
        let authorization = vapid(&self.push_key()?, &subscription.endpoint)?;
        let response = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(internal)?
            .post(&subscription.endpoint)
            .header("TTL", "86400")
            .header("Urgency", if urgent { "high" } else { "normal" })
            .header("Content-Encoding", "aes128gcm")
            .header("Content-Type", "application/octet-stream")
            .header("Authorization", authorization)
            .body(encrypted)
            .send()
            .await
            .map_err(internal)?;
        Ok(response.status())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(text: &str) -> Vec<u8> {
        B64.decode(text.split_whitespace().collect::<String>())
            .unwrap()
    }

    #[test]
    fn encrypts_the_rfc_8291_example() {
        let ecdh = decode("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs");
        let auth = decode("BTBZMqHH6r4Tts7J_aSIgg");
        let ua_public = decode(
            "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcx
             aOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
        );
        let as_public = decode(
            "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIg
             Dll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8",
        );
        let salt: [u8; 16] = decode("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap();
        let body = seal(
            &ecdh,
            &auth,
            &ua_public,
            &as_public,
            &salt,
            b"When I grow up, I want to be a watermelon",
        )
        .unwrap();
        assert_eq!(
            B64.encode(body),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27ml\
             mlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPT\
             pK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
                .split_whitespace()
                .collect::<String>()
        );
    }

    #[test]
    fn a_fresh_message_decrypts_with_the_browser_key() {
        let rng = SystemRandom::new();
        let browser =
            agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).unwrap();
        let browser_public = browser.compute_public_key().unwrap().as_ref().to_vec();
        let mut auth = [0; 16];
        rng.fill(&mut auth).unwrap();
        let subscription = PushSubscription {
            endpoint: "https://fcm.googleapis.com/fcm/send/x".into(),
            p256dh: B64.encode(&browser_public),
            auth: B64.encode(auth),
            labels: PushLabels::default(),
        };
        let body = encrypt(&subscription, br#"{"title":"Hi"}"#).unwrap();
        assert_eq!(&body[16..20], &RECORD_SIZE.to_be_bytes());
        assert_eq!(
            open(&body, browser, &browser_public, &auth),
            br#"{"title":"Hi"}"#
        );
    }

    #[test]
    fn vapid_header_is_a_verifiable_es256_token() {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        let header = vapid(&key, "https://web.push.apple.com/abc?x=1").unwrap();
        let (token, public) = header
            .strip_prefix("vapid t=")
            .unwrap()
            .split_once(", k=")
            .unwrap();
        assert_eq!(decode(public), key.public_key().as_ref());
        let (unsigned, signature) = token.rsplit_once('.').unwrap();
        ring::signature::UnparsedPublicKey::new(
            &ring::signature::ECDSA_P256_SHA256_FIXED,
            key.public_key().as_ref(),
        )
        .verify(unsigned.as_bytes(), &decode(signature))
        .unwrap();
        let claims: serde_json::Value =
            serde_json::from_slice(&decode(unsigned.split_once('.').unwrap().1)).unwrap();
        assert_eq!(claims["aud"], "https://web.push.apple.com");
        assert_eq!(claims["sub"], CONTACT);
    }

    #[test]
    fn accepts_only_browser_push_services() {
        for good in [
            "https://fcm.googleapis.com/fcm/send/abc",
            "https://web.push.apple.com/QH",
            "https://updates.push.services.mozilla.com/wpush/v2/x",
            "https://wns2-par02p.notify.windows.com/w/?token=x",
        ] {
            assert!(allowed_endpoint(good), "{good}");
        }
        for bad in [
            "http://fcm.googleapis.com/fcm/send/abc",
            "https://fcm.googleapis.com.example.net/x",
            "https://evilfcm.googleapis.com.attacker/x",
            "https://user:pass@fcm.googleapis.com/x",
            "https://127.0.0.1/x",
            "not a url",
        ] {
            assert!(!allowed_endpoint(bad), "{bad}");
        }
    }

    fn summary(status: ThreadStatus, failure: Option<&str>) -> ThreadSummary {
        let mut thread = crate::service::summary(
            "claude",
            verre_agent_api::SessionRecord {
                native_id: "a".into(),
                title: "A".into(),
                preview: None,
                cwd: None,
                created_at: None,
                updated_at: 1,
                source: verre_proto::ThreadSource::Verre,
                origin: None,
                model: None,
                resumable: true,
                parent_native_id: None,
                internal: false,
            },
        );
        thread.status = status;
        thread.unseen_failure_id = failure.map(str::to_owned);
        thread.live = true;
        thread
    }

    #[test]
    fn a_released_thread_is_forgotten() {
        let root = tempfile::tempdir().unwrap();
        let home = crate::home::Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let core = crate::Core::new(home, crate::registry::Registry::default());
        core.push_thread_changed(&summary(ThreadStatus::Running, None));
        assert_eq!(core.push.seen.lock().unwrap().len(), 1);
        let mut released = summary(ThreadStatus::Idle, None);
        released.live = false;
        core.push_thread_changed(&released);
        assert!(core.push.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn pushes_on_status_changes_only() {
        use ThreadStatus::*;
        let after = summary(AwaitingInput, None);
        assert_eq!(transition(None, &after), None, "first sighting");
        assert_eq!(
            transition(Some(&(Running, None)), &after),
            Some(PushKind::NeedsInput)
        );
        assert_eq!(transition(Some(&(AwaitingInput, None)), &after), None);
        let failed = summary(Error, Some("f1"));
        assert_eq!(
            transition(Some(&(Running, None)), &failed),
            Some(PushKind::Failed)
        );
        assert_eq!(transition(Some(&(Error, Some("f1".into()))), &failed), None);
        assert_eq!(
            transition(Some(&(Error, Some("f0".into()))), &failed),
            Some(PushKind::Failed),
            "a new failure"
        );
        assert_eq!(
            transition(Some(&(Running, None)), &summary(Error, None)),
            None,
            "a failure already seen"
        );
        assert_eq!(
            transition(Some(&(Running, None)), &summary(Idle, None)),
            None
        );
    }

    fn open(
        seen: &[u8],
        browser: agreement::EphemeralPrivateKey,
        public: &[u8],
        auth: &[u8],
    ) -> Vec<u8> {
        let salt = &seen[..16];
        let id_len = seen[20] as usize;
        let sender = &seen[21..21 + id_len];
        let mut record = seen[21 + id_len..].to_vec();
        let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, sender);
        let secret = agreement::agree_ephemeral(browser, &peer, |secret| secret.to_vec()).unwrap();
        let key_info = [b"WebPush: info\0".as_slice(), public, sender].concat();
        let ikm = hkdf(auth, &secret, &[&key_info], 32).unwrap();
        let cek = hkdf(salt, &ikm, &[b"Content-Encoding: aes128gcm\0"], 16).unwrap();
        let nonce = hkdf(salt, &ikm, &[b"Content-Encoding: nonce\0"], 12).unwrap();
        let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &cek).unwrap());
        let plain = key
            .open_in_place(
                aead::Nonce::try_assume_unique_for_key(&nonce).unwrap(),
                aead::Aad::empty(),
                &mut record,
            )
            .unwrap();
        plain[..plain.len() - 1].to_vec()
    }

    #[tokio::test]
    async fn delivers_encrypted_pushes_to_devices_that_are_away() {
        use axum::{body::Bytes, http::HeaderMap, routing::post, Router};

        let (tx, mut rx) = mpsc::unbounded_channel();
        let status = Arc::new(std::sync::atomic::AtomicU16::new(201));
        let app = Router::new().route(
            "/push",
            post({
                let status = status.clone();
                move |headers: HeaderMap, body: Bytes| {
                    let _ = tx.send((headers, body.to_vec()));
                    let code = status.load(std::sync::atomic::Ordering::SeqCst);
                    async move { axum::http::StatusCode::from_u16(code).unwrap() }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/push", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let root = tempfile::tempdir().unwrap();
        let home = crate::home::Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let core = Core::new(home, crate::registry::Registry::default());
        tokio::spawn(core.clone().push_worker());
        let rng = SystemRandom::new();
        let browser =
            agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).unwrap();
        let public = browser.compute_public_key().unwrap().as_ref().to_vec();
        let auth = [7u8; 16];
        let subscription = PushSubscription {
            endpoint: endpoint.clone(),
            p256dh: B64.encode(&public),
            auth: B64.encode(auth),
            labels: PushLabels {
                finished: "Finished".into(),
                needs_input: "Needs your input".into(),
                failed: "Failed".into(),
                enabled: "On".into(),
            },
        };
        core.home
            .change_state(|state| {
                state.devices.insert(
                    "phone".into(),
                    crate::home::Device {
                        token_hash: String::new(),
                        lan: false,
                        details: verre_proto::rpc::RemoteDevice {
                            manage_host: false,
                            id: "phone".into(),
                            name: "Phone".into(),
                            created_at: 0,
                            last_seen_at: None,
                            current: false,
                        },
                        push: Some(subscription.clone()),
                    },
                );
            })
            .unwrap();
        assert!(core.push_status("phone", true).unwrap().subscribed);

        let thread = summary(ThreadStatus::Running, None);
        core.push_thread_changed(&thread);
        core.push_thread_changed(&summary(ThreadStatus::AwaitingInput, None));
        let (headers, body) = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(headers["content-encoding"], "aes128gcm");
        assert_eq!(headers["urgency"], "high");
        assert_eq!(headers["ttl"], "86400");
        assert!(headers["authorization"]
            .to_str()
            .unwrap()
            .starts_with("vapid t="));
        let message: serde_json::Value =
            serde_json::from_slice(&open(&body, browser, &public, &auth)).unwrap();
        assert_eq!(message["title"], "A");
        assert_eq!(
            message["body"],
            format!("Needs your input · {}", crate::hostname())
        );
        assert_eq!(message["threadId"], "claude:a");

        // A device with Verre on screen gets nothing; the push service reporting the subscription
        // gone removes it.
        let window = core.presence_join("phone");
        core.set_presence(window.id(), true);
        core.push_thread(&thread, PushKind::Finished);
        core.set_presence(window.id(), false);
        status.store(410, std::sync::atomic::Ordering::SeqCst);
        core.push_thread(&thread, PushKind::Failed);
        let (_, body) = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!body.is_empty());
        tokio::time::timeout(Duration::from_secs(10), async {
            while core.push_status("phone", true).unwrap().subscribed {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert!(rx.try_recv().is_err(), "the visible device was skipped");

        // A message queued for a subscription that has since gone is dropped.
        core.deliver(&Job {
            device: "phone".into(),
            subscription: subscription.clone(),
            title: "Late".into(),
            body: String::new(),
            thread_id: None,
            urgent: false,
        })
        .await;
        assert!(
            rx.try_recv().is_err(),
            "a removed subscription gets nothing"
        );

        let params = |p256dh: &str, auth: &str, label: &str| PushSubscribeParams {
            endpoint: "https://fcm.googleapis.com/fcm/send/abc".into(),
            p256dh: p256dh.into(),
            auth: auth.into(),
            labels: PushLabels {
                finished: label.into(),
                ..subscription.labels.clone()
            },
        };
        let key = B64.encode(&public);
        let secret = B64.encode(auth);
        assert!(core
            .push_subscribe("phone", params(&key, &B64.encode([1u8; 8]), "Done"))
            .is_err());
        assert!(core
            .push_subscribe("phone", params(&B64.encode([4u8; 33]), &secret, "Done"))
            .is_err());
        assert!(core
            .push_subscribe("phone", params(&key, &secret, &"x".repeat(LABEL_BYTES + 1)))
            .is_err());
    }
}
