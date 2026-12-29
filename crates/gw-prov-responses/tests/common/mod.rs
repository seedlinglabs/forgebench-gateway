//! The smallest gateway around a translator: what the pipeline does with its results.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use bytes::Bytes;
use gw_http_client::provider_error;
use gw_prov_responses::Responses;
use gw_types::{
    ApiRequest, AuthStyle, Call, Dialect, GatewayError, JsonText, Outcome, Prepared, Proof,
    ReplyHead, Secret, State, Target, Translator, Value, render,
};
use gw_wire::observe::{Ending, Evidence, UsageObserver};

/// How the provider's body stops.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum End {
    Clean,
    Broken,
}

pub struct Seen {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    pub call: Call,
    pub answer: Option<Answer>,
}

/// What the client gets. `None` stands for an error that the provider client makes.
pub struct Answer {
    pub status: u16,
    pub stream: bool,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub clean: bool,
    pub outcome: Outcome,
    pub error: Option<GatewayError>,
}

pub fn answer(error: GatewayError) -> Answer {
    let rendered = render(&error, Dialect::OpenAi);
    let headers = rendered.headers.into_iter().map(|(n, v)| (n.to_owned(), v)).collect();
    Answer {
        status: rendered.status,
        stream: false,
        headers,
        body: rendered.body.to_vec(),
        clean: true,
        outcome: match error.proof {
            // The provider finished, and only the client's copy could not be written.
            Proof::Final(_) => {
                Outcome { state: State::Complete, status: Some(200), proof: error.proof }
            }
            proof => Outcome { state: State::Failed, status: error.status, proof },
        },
        error: Some(error),
    }
}

/// Send one request and hand the reply over in these chunks. `None` if nothing came back.
pub fn run(
    translator: Responses,
    target: &Target,
    text: JsonText,
    reply: Option<(&ReplyHead, &[Vec<u8>], End)>,
) -> Result<Seen, GatewayError> {
    let alias = text.member_value("model").and_then(|m| Some(m.as_str()?.to_owned())).unwrap();
    let stream = text.member_value("stream") == Some(Value::Bool(true));
    let request = ApiRequest {
        op: gw_types::Operation::Responses,
        alias: alias.into(),
        stream,
        text,
        upload: None,
        headers: Vec::new(),
    };
    let Prepared { out, call, reply: reader } = translator.prepare(&request, target)?;
    let mut headers: Vec<_> =
        out.headers.iter().map(|(n, v)| ((*n).to_owned(), v.clone())).collect();
    let key = target.key.expose();
    headers.push(match out.auth {
        AuthStyle::Bearer => ("authorization".into(), format!("Bearer {key}")),
        AuthStyle::ApiKey => ("api-key".into(), key.to_owned()),
        _ => panic!("unexpected credential style"),
    });
    let mut seen = Seen { url: out.url, headers, body: out.body.to_bytes(), call, answer: None };
    let Some((head, chunks, end)) = reply else { return Ok(seen) };
    let secrets = Responses::secrets(target);
    if !(200..300).contains(&head.status) {
        let body = chunks.concat();
        let secrets = secrets.iter().map(Secret::expose);
        let error = provider_error(head.status, &head.headers, &body, secrets);
        seen.answer = Some(answer(translator.withhold(error, &seen.body)));
        return Ok(seen);
    }
    if !stream {
        if end == End::Clean {
            seen.answer = Some(match reader.buffered(head, chunks.concat().into()) {
                Ok(reply) => Answer {
                    status: reply.status,
                    stream: false,
                    headers: vec![("content-type".into(), reply.mime.into())],
                    body: reply.body.to_vec(),
                    clean: true,
                    outcome: reply.outcome,
                    error: None,
                },
                Err(error) => answer(error),
            });
        }
        return Ok(seen);
    }
    let mut observer = UsageObserver::new(request.op, target.family).unwrap();
    let mut stage = reader.stream(head);
    let (mut body, mut clean) = (Vec::new(), true);
    let mut fed = Ok(());
    for chunk in chunks {
        let before = body.len();
        fed = stage.feed(chunk, &mut body);
        observer.feed(&body[before..]).unwrap();
        if fed.is_err() {
            break;
        }
    }
    let before = body.len();
    let result = match (fed, end) {
        (Err(error), _) => Err(Some(error)),
        (Ok(()), End::Broken) => Err(None),
        (Ok(()), End::Clean) => stage.finish(&mut body).map_err(Some),
    };
    observer.feed(&body[before..]).unwrap();
    let outcome = match result {
        Ok(outcome) => {
            let usage_final = matches!(outcome.proof, Proof::Final(_));
            let evidence = Evidence { usage_final, private_usage: None };
            let outside = observer.end(Ending::Clean(evidence)).outcome(Some(200));
            assert_eq!(outside, outcome, "the stage and an observer behind it disagree");
            outcome
        }
        // Nothing was written, so the client still gets a status.
        Err(error) if body.is_empty() => {
            seen.answer = error.map(answer);
            return Ok(seen);
        }
        Err(error) => {
            let error = error.unwrap_or_else(|| GatewayError::transport("ReadError"));
            let written = body.len();
            stage.failure(&error, &mut body);
            // Without bytes for the client the connection breaks.
            clean = body.len() > written;
            observer.feed(&body[written..]).unwrap();
            let ending = if clean { Ending::Clean(Evidence::default()) } else { Ending::Failed };
            observer.end(ending).outcome(Some(200))
        }
    };
    seen.answer = Some(Answer {
        status: 200,
        stream: true,
        headers: vec![("content-type".into(), "text/event-stream; charset=utf-8".into())],
        body,
        clean,
        outcome,
        error: None,
    });
    Ok(seen)
}
