use serde::Deserialize;
use serde_json::{Value, json};
use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

const ENDPOINT: &str = "/v1/systemone";
const QUESTION: &str = "replaced";
const FALLBACK_MODEL: &str = "PPLX Decider Flash 4B";
const MAX_KEY_BYTES: u64 = 4096;
const MAX_REPLY_BYTES: u64 = 16 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_millis(250);

pub(crate) struct Model {
    url: String,
    key: Option<String>,
    agent: ureq::Agent,
}

pub(crate) struct Decision {
    pub(crate) probability: f64,
    pub(crate) model: String,
}

#[derive(Deserialize)]
struct Reply {
    answers: Answers,
    model: Option<Value>,
}

#[derive(Deserialize)]
struct Answers {
    replaced: Answer,
}

#[derive(Deserialize)]
struct Answer {
    probabilities: Probabilities,
}

#[derive(Deserialize)]
struct Probabilities {
    replaced: f64,
    still_true: Option<f64>,
}

impl Model {
    pub(crate) fn new(address: &str, key_file: Option<&Path>) -> Option<Self> {
        let authority = address.strip_prefix("http://")?;
        let authority = authority.strip_suffix(ENDPOINT).or_else(|| authority.strip_suffix('/')).unwrap_or(authority);
        let address: SocketAddr = authority.parse().ok()?;
        if !address.ip().is_loopback() || address.port() == 0 {
            return None;
        }
        let key = match key_file {
            Some(path) => {
                if !std::fs::metadata(path).ok()?.is_file() {
                    return None;
                }
                let mut raw = String::new();
                File::open(path).ok()?.take(MAX_KEY_BYTES + 1).read_to_string(&mut raw).ok()?;
                let key = raw.trim();
                if raw.len() as u64 > MAX_KEY_BYTES || key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
                    return None;
                }
                Some(key.to_owned())
            }
            None => None,
        };
        let config = ureq::Agent::config_builder().proxy(None).max_redirects(0).timeout_global(Some(REQUEST_TIMEOUT)).build();
        Some(Self { url: format!("http://{address}{ENDPOINT}"), key, agent: ureq::Agent::new_with_config(config) })
    }

    pub(crate) fn replaced(&self, older: &str, newer: &str) -> Option<Decision> {
        let payload = json!({
            "state": {"saved_note": older, "newer_note": newer},
            "questions": {
                (QUESTION): {
                    "type": "choice",
                    "instructions": "Does the newer note make the saved note untrue today? Plans, proposals and rejected ideas do not change it.",
                    "criteria": {
                        "replaced": "The saved note is no longer true",
                        "still_true": "The saved note is still true, or the newer note is about something else"
                    }
                }
            }
        });
        let payload = serde_json::to_vec(&payload).ok()?;
        let mut request = self.agent.post(&self.url).header("Content-Type", "application/json");
        if let Some(key) = &self.key {
            request = request.header("Authorization", format!("Bearer {key}"));
        }
        let mut response = request.send(payload.as_slice()).ok()?;
        if !response.status().is_success() {
            return None;
        }
        let bytes = response.body_mut().with_config().limit(MAX_REPLY_BYTES).read_to_vec().ok()?;
        let response: Reply = serde_json::from_slice(&bytes).ok()?;
        let Probabilities { replaced: probability, still_true } = response.answers.replaced.probabilities;
        if !(0.85..=1.0).contains(&probability) || still_true.is_some_and(|p| !(0.0..=1.0).contains(&p)) {
            return None;
        }
        let model = response
            .model
            .as_ref()
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| {
                !name.is_empty() && name.len() <= 128 && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b" /_.:-".contains(&byte))
            })
            .filter(|name| crate::redact::redact_credentials(name) == *name)
            .unwrap_or(FALLBACK_MODEL)
            .to_owned();
        Some(Decision { probability, model })
    }
}

#[cfg(test)]
#[path = "../tests/support/http.rs"]
mod test_http;

#[cfg(test)]
mod tests {
    use super::test_http::read_request;
    use super::*;
    use serde_json::{Value, json};
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    fn serve(handler: impl FnOnce(&mut TcpStream, String, Value) + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let (headers, body) = read_request(&mut stream);
            handler(&mut stream, headers, body);
        });
        address
    }

    fn reply(stream: &mut TcpStream, status: &str, headers: &str, body: &str) {
        write!(stream, "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{headers}\r\n{body}", body.len()).unwrap();
    }

    #[test]
    fn sends_choice_and_accepts_threshold() {
        let (send, recv) = mpsc::channel();
        let address = serve(move |stream, header, request| {
            send.send((header, request)).unwrap();
            reply(
                stream,
                "200 OK",
                "",
                &json!({
                    "model": "vendor/clef",
                    "answers": {"replaced": {"probabilities": {"replaced": 0.85}, "confidence": 0.1}}
                })
                .to_string(),
            );
        });
        let key = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(key.path(), "local-key\n").unwrap();
        let decision = Model::new(&address, Some(key.path())).unwrap().replaced("old", "new").unwrap();
        let (header, request) = recv.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(header.starts_with("POST /v1/systemone HTTP/1.1\r\n"));
        assert!(header.to_ascii_lowercase().contains("authorization: bearer local-key\r\n"));
        assert_eq!(request["state"], json!({"saved_note": "old", "newer_note": "new"}));
        assert_eq!(
            request["questions"],
            json!({"replaced": {
                "type": "choice",
                "instructions": "Does the newer note make the saved note untrue today? Plans, proposals and rejected ideas do not change it.",
                "criteria": {"replaced": "The saved note is no longer true", "still_true": "The saved note is still true, or the newer note is about something else"}
            }})
        );
        assert_eq!(decision.probability, 0.85);
        assert_eq!(decision.model, "vendor/clef");
    }

    #[test]
    fn rejects_malformed_low_or_unrelated_answers() {
        for body in [
            "broken",
            r#"{"answers":{"replaced":{"confidence":0.99}}}"#,
            r#"{"answers":{"replaced":{"probabilities":{"replaced":0.84,"still_true":0.16}}}}"#,
            r#"{"answers":{"away":{"probabilities":{"replaced":0.99}}}}"#,
            r#"{"answers":{"replaced":{"probabilities":{"replaced":1.01}}}}"#,
            r#"{"answers":{"replaced":{"probabilities":{"replaced":0.99,"still_true":2.0}}}}"#,
        ] {
            let address = serve(move |stream, _, _| reply(stream, "200 OK", "", body));
            assert!(Model::new(&address, None).unwrap().replaced("old", "new").is_none());
        }
    }

    #[test]
    fn rejects_duplicate_replacement_probabilities() {
        let body = r#"{"answers":{"replaced":{"probabilities":{"replaced":0.10,"replaced":0.99}}}}"#;
        let address = serve(move |stream, _, _| reply(stream, "200 OK", "", body));
        assert!(Model::new(&address, None).unwrap().replaced("old", "new").is_none());
    }

    #[test]
    fn rejects_redirects_and_oversized_answers() {
        let address = serve(|stream, _, _| reply(stream, "302 Found", "Location: http://192.0.2.1/away\r\n", ""));
        assert!(Model::new(&address, None).unwrap().replaced("old", "new").is_none());
        let address = serve(|stream, _, _| {
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\n\r\n");
            let _ = stream.write_all(&vec![b' '; 1048576]);
        });
        assert!(Model::new(&address, None).unwrap().replaced("old", "new").is_none());
    }

    #[test]
    fn returns_no_decision_when_the_server_is_away() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        assert!(Model::new(&address, None).unwrap().replaced("old", "new").is_none());
    }

    #[test]
    fn times_out_on_slow_response() {
        let address = serve(|stream, _, _| {
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n");
            for _ in 0..100 {
                thread::sleep(Duration::from_millis(25));
                if stream.write_all(b" ").is_err() {
                    break;
                }
            }
        });
        let start = Instant::now();
        assert!(Model::new(&address, None).unwrap().replaced("old", "new").is_none());
        assert!(start.elapsed() < Duration::from_millis(850));
    }

    #[test]
    fn accepts_only_numeric_http_loopback() {
        for address in [
            "http://192.0.2.1:8010",
            "http://localhost:8010",
            "https://127.0.0.1:8010",
            "http://127.0.0.1:8010@192.0.2.1",
            "http://127.0.0.1:8010/away",
            "http://127.0.0.1:8010?away",
        ] {
            assert!(Model::new(address, None).is_none(), "{address}");
        }
        assert!(Model::new("http://[::1]:8010", None).is_some());
    }
}
