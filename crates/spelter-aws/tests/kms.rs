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
