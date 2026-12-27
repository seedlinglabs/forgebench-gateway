//! Rules that need no recording: damaged streams, replicas, secrets and wrong settings.

mod common;

use gw_golden::Reply;
use gw_types::{
    Destination, ErrorKind, Family, GatewayError, Operation, Prepared, Proof, ReplyHead, Secret,
    Sent, Target,
};
use std::path::Path;
use std::time::Duration;

fn target(family: &'static str, model: &str, destination: Destination) -> Target {
    Target {
        family: Family(family),
        model: model.into(),
        key: Secret::new("provider-key-1"),
        destination,
        timeout: Duration::from_secs(300),
        replicas: Vec::new(),
    }
}

fn azure(resource: &str) -> Target {
    let resource = resource.to_owned();
    target("azure", "gpt", Destination::Azure { resource, api_version: None })
}

fn prepare(target: &Target, body: &str) -> Result<Prepared, GatewayError> {
    let table = common::registry();
    let request = common::request(body.as_bytes()).unwrap();
    table.get(target.family, Operation::Chat).unwrap().prepare(&request, target)
}

const HELLO: &str = r#"{"model":"a","messages":[{"role":"user","content":"x"}],"stream":true}"#;

#[test]
fn a_damaged_bedrock_stream_never_ends_well() {
    let root = Path::new("../gw-golden/corpus");
    let file = root.join("bedrock/chat/stream/clean.json");
    let case = gw_golden::case::load(root, &file).unwrap();
    let Reply::Answer { chunks, .. } = &case.replies()[0] else { panic!() };
    let good = chunks.concat();
    let target = common::target(&case);
    let run = |stream: &[u8]| {
        let mut stage = prepare(&target, HELLO)
            .unwrap()
            .reply
            .stream(&ReplyHead { status: 200, headers: Vec::new() });
        let mut out = Vec::new();
        let fed = stage.feed(stream, &mut out);
        let result = fed.and_then(|()| stage.finish(&mut out));
        if let Err(error) = &result {
            stage.failure(error, &mut out);
        }
        (result, String::from_utf8(out).unwrap())
    };
    let (outcome, text) = run(&good);
    assert!(matches!(outcome.unwrap().proof, Proof::Final(_)) && text.ends_with("[DONE]\n\n"));
    for at in 0..good.len() {
        let mut bad = good.clone();
        bad[at] ^= 1 << (at % 8);
        for stream in [&bad[..], &good[..at]] {
            let (result, text) = run(stream);
            let error = result.unwrap_err();
            assert_eq!((error.kind, error.proof), (ErrorKind::ReplyRejected, Proof::Unknown));
            assert!(!text.contains("[DONE]") && !text.contains("usage"), "{at}");
        }
    }
}

#[test]
fn replicas_get_the_same_body_at_their_own_address() {
    let mut main = azure("East-1");
    let west = Target { key: Secret::new("provider-key-2"), ..azure("west") };
    main.replicas = vec![west.clone()];
    let prepared = prepare(&main, HELLO).unwrap();
    assert_eq!(prepared.out.url, "https://east-1.openai.azure.com/openai/v1/chat/completions");
    let other = gw_prov_cloud::replica(&prepared.out, &main, &west).unwrap();
    assert_eq!(other.url, "https://west.openai.azure.com/openai/v1/chat/completions");
    assert_eq!(other.body.to_bytes(), prepared.out.body.to_bytes());
    let other = Target { model: "gpt-2".into(), ..west.clone() };
    assert!(gw_prov_cloud::replica(&prepared.out, &main, &other).is_err());
    assert!(gw_prov_cloud::replica(&prepared.out, &main, &azure("-bad")).is_err());

    // Either key can come back in an error.
    let error = br#"{"error":{"message":"provider-key-2 or provider-key-1","code":429}}"#;
    let head = ReplyHead { status: 200, headers: Vec::new() };
    let error = prepared.reply.buffered(&head, error.as_slice().into()).unwrap_err();
    assert_eq!((&*error.message, error.status), ("*** or ***", Some(429)));

    // No other family has them.
    let cohere = Target { replicas: vec![west], ..target("cohere", "m", Destination::Fixed) };
    assert_eq!(prepare(&cohere, HELLO).unwrap_err().message, "Ordered replicas require Azure chat");
}

#[test]
fn a_request_never_carries_the_credential() {
    for target in [
        azure("east"),
        target("azureai", "m", Destination::AzureAi { resource: "east".into() }),
        target("bedrock", "m", Destination::Bedrock { region: "us-east-1".into() }),
        target("cohere", "m", Destination::Fixed),
    ] {
        let prepared = prepare(&target, HELLO).unwrap();
        assert!(!format!("{prepared:?}").contains("provider-key"));
        assert!(!String::from_utf8_lossy(&prepared.out.body.to_bytes()).contains("provider-key"));
        // The destination must be the one of the family.
        let wrong =
            Target { destination: Destination::Customer { host: "x.example".into() }, ..target };
        if wrong.family != Family("cohere") {
            let error = prepare(&wrong, HELLO).unwrap_err();
            assert_eq!((error.kind, error.sent), (ErrorKind::Unsupported, Sent::No));
        }
    }
}

#[test]
fn only_a_lost_connection_is_told_to_azure_clients() {
    let start = || {
        prepare(&azure("east"), HELLO)
            .unwrap()
            .reply
            .stream(&ReplyHead { status: 200, headers: Vec::new() })
    };
    let lost = GatewayError::reply_rejected("ReadError: provider-key-1");
    let mut out = Vec::new();
    start().failure(&lost, &mut out);
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("provider stream for a broke: ReadError: ***") && !text.contains("DONE"));

    let mut out = Vec::new();
    let mut stage = start();
    let error = stage.finish(&mut out).unwrap_err();
    stage.failure(&error, &mut out);
    assert_eq!((&*error.message, out.len()), ("Incomplete Azure stream", 0));
}

#[test]
fn hostile_nesting_is_refused() {
    for family in ["azure", "bedrock"] {
        let target = match family {
            "azure" => azure("east"),
            _ => target("bedrock", "m", Destination::Bedrock { region: "us-east-1".into() }),
        };
        let deep = "[".repeat(200_000);
        let head = ReplyHead { status: 200, headers: Vec::new() };
        let reply = prepare(&target, HELLO).unwrap().reply;
        assert!(reply.buffered(&head, deep.clone().into()).is_err());
        let mut out = Vec::new();
        let mut stage = prepare(&target, HELLO).unwrap().reply.stream(&head);
        assert!(stage.feed(format!("data: {deep}\n\n").as_bytes(), &mut out).is_err());
    }
}
