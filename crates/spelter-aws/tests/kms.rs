use aws_sdk_kms::{
    Client,
    operation::{
        decrypt::DecryptOutput, encrypt::EncryptInput, generate_data_key::GenerateDataKeyOutput,
    },
    primitives::Blob,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use spelter::{DataKey, KeySource};
use spelter_aws::{Aws, emulator};

const CANARY: &[u8; 32] = b"private-test-key-never-log-this!";

fn clean(text: &str) {
    assert!(!text.contains(std::str::from_utf8(CANARY).unwrap()));
    assert!(!text.contains(&STANDARD.encode(CANARY)));
    assert!(!text.contains(&format!("{CANARY:?}")));
}

#[test]
fn kms_diagnostics_redact_key_bytes() {
    let key = DataKey::new(*CANARY);
    let blob = Blob::new(key.expose().to_vec());
    let request = EncryptInput::builder()
        .key_id("example")
        .plaintext(blob.clone())
        .build()
        .unwrap();
    let generated = GenerateDataKeyOutput::builder()
        .plaintext(blob.clone())
        .build();
    let decrypted = DecryptOutput::builder().plaintext(blob).build();
    clean(&format!("{key:?} {request:?} {generated:?} {decrypted:?}"));
}

#[tokio::test]
#[ignore = "scripts/aws-local provides an isolated loopback KMS endpoint"]
async fn kms_binds_both_paths_to_the_stage() {
    let config = emulator::config().await.unwrap();
    let response = Client::new(&config).create_key().send().await.unwrap();
    let arn = response.key_metadata().unwrap().arn().unwrap();
    let source = Aws::from_config(config).kms(arn);
    assert!(source.id().contains(arn));
    let (generated, envelope) = source.generate("alpha", "prod").await.unwrap();
    let key = DataKey::new(*CANARY);
    let wrapped = source.wrap("alpha", "prod", &key).await.unwrap();
    clean(&format!("{key:?} {wrapped} {envelope}"));
    for (expected, payload) in [(generated, envelope), (key, wrapped)] {
        let recovered = source.unwrap("alpha", "prod", &payload).await.unwrap();
        assert!(expected.expose() == recovered.expose());
        for (stack, stage) in [("beta", "prod"), ("alpha", "dev")] {
            let err = source.unwrap(stack, stage, &payload).await.unwrap_err();
            clean(&format!("{err:?} {err}"));
        }
    }
}

#[tokio::test]
#[ignore = "scripts/aws-local provides an isolated loopback KMS endpoint"]
async fn kms_distinguishes_wrong_key_region_disabled_and_pending_deletion() {
    let config = emulator::config().await.unwrap();
    let kms = Client::new(&config);
    let create = || async {
        kms.create_key()
            .send()
            .await
            .unwrap()
            .key_metadata()
            .unwrap()
            .arn()
            .unwrap()
            .to_owned()
    };
    let arn = create().await;
    let other = create().await;
    let aws = Aws::from_config(config.clone());
    let source = aws.kms(&arn);
    let (_, payload) = source.generate("shop", "prod").await.unwrap();
    let error = aws
        .kms(other)
        .unwrap("shop", "prod", &payload)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("wrong key") && error.to_string().contains("Exception"),
        "{error}"
    );
    let alias = arn.replace(":key/", ":alias/");
    let error = aws.kms(alias).generate("shop", "prod").await.unwrap_err();
    assert!(error.to_string().contains("Aliases"), "{error}");
    let west = config
        .to_builder()
        .region(aws_config::Region::new("eu-west-1"))
        .build();
    let error = Aws::from_config(west)
        .kms(&arn)
        .generate("shop", "prod")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("wrong KMS region"), "{error}");
    kms.disable_key().key_id(&arn).send().await.unwrap();
    let error = source.unwrap("shop", "prod", &payload).await.unwrap_err();
    assert!(
        error.to_string().contains("key disabled") && error.to_string().contains("Exception"),
        "{error}"
    );
    kms.enable_key().key_id(&arn).send().await.unwrap();
    kms.schedule_key_deletion()
        .key_id(&arn)
        .pending_window_in_days(7)
        .send()
        .await
        .unwrap();
    let error = source.unwrap("shop", "prod", &payload).await.unwrap_err();
    assert!(
        error.to_string().contains("key pending deletion")
            && error.to_string().contains("KMSInvalidStateException"),
        "{error}"
    );
}

#[tokio::test]
async fn kms_retries_temporary_failures_and_only_reports_public_codes() {
    use aws_sdk_kms::config::{Credentials, SharedCredentialsProvider, retry::RetryConfig};
    use axum::{Router, http::StatusCode, routing::post};
    use spelter::{
        ErrorKind, MemoryState, Options, Stack, StateStore, WrappedKey, serde_json::json,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    // Test the whole deployer error path, including the source error boundary.
    // The stand-in always fails. Supply no real credentials or SDK defaults.
    for (status, code, reason, attempts) in [
        (400, "AccessDeniedException", "access denied", 1),
        (400, "IncorrectKeyException", "wrong key", 1),
        (400, "DisabledException", "key disabled", 1),
        (400, "ThrottlingException", "temporary", 3),
        (500, "KMSInternalException", "temporary", 3),
        (503, "ServiceUnavailable", "temporary", 3),
    ] {
        let count = Arc::new(AtomicUsize::new(0));
        let requests = count.clone();
        let server = Router::new().route(
            "/",
            post(move || {
                requests.fetch_add(1, Ordering::SeqCst);
                async move {
                    (
                        StatusCode::from_u16(status).unwrap(),
                        [("content-type", "application/x-amz-json-1.1")],
                        json!({
                            "__type":code,"message":std::str::from_utf8(CANARY).unwrap(),
                            "detail":"private service response"
                        })
                        .to_string(),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let config = aws_config::SdkConfig::builder()
            .region(aws_config::Region::new("us-east-1"))
            .endpoint_url(format!("http://{addr}"))
            .credentials_provider(SharedCredentialsProvider::new(Credentials::new(
                "example", "example", None, None, "test",
            )))
            .behavior_version(aws_config::BehaviorVersion::latest())
            .retry_config(RetryConfig::disabled())
            .build();
        let source = Aws::from_config(config).kms("arn:aws:kms:us-east-1:000000000000:key/test");
        let store = MemoryState::new();
        // Exercise both the new-stage GenerateDataKey path and Decrypt of
        // an existing envelope. The SDK config above disables global retries.
        if code == "ThrottlingException" || code == "AccessDeniedException" {
            let envelope = WrappedKey {
                source: source.id().into(),
                wrapped_at: 1,
                payload: json!("AAAA"),
            };
            store
                .lock("shop", "prod")
                .await
                .unwrap()
                .put_key(&envelope)
                .await
                .unwrap();
        }
        let app = Stack::new("shop")
            .state(store)
            .key_source(source)
            .program(|_| async { Ok(()) });
        let error = app.deploy(&Options::stage("prod")).await.unwrap_err();
        handle.abort();
        let message = format!("{error} {error:?}");
        clean(&message);
        assert!(!message.contains("private service response"));
        assert!(
            message.contains(code) && message.contains(reason),
            "{message}"
        );
        assert_eq!(
            error.kind(),
            if attempts == 1 {
                ErrorKind::Invalid
            } else {
                ErrorKind::NotReady
            }
        );
        assert_eq!(count.load(Ordering::SeqCst), attempts, "{code}");
    }
}
