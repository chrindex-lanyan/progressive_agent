use super::*;
use crate::images::{ImageSource, InputImage};
use crate::providers::chat::{ChatClient, build_request};
use tokio_util::sync::CancellationToken;

fn config(profile: Profile) -> ProviderConfig {
    ProviderConfig {
        profile,
        vision_enabled: true,
        base_url: "http://127.0.0.1:9/v1".into(),
        model: "explicit-model".into(),
        ..ProviderConfig::default()
    }
}

fn message() -> Value {
    let images = [
        crate::images::tests::png_bytes(2, 3, false),
        crate::images::tests::jpeg_bytes(),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, bytes)| {
        let info = crate::images::inspect(&bytes).unwrap();
        InputImage {
            source: ImageSource {
                path: format!("image-{index}.bin"),
            }
            .into(),
            asset: crate::images::reference(&bytes),
            media_type: info.media_type.into(),
            width: info.width,
            height: info.height,
        }
        .inline(&bytes)
        .unwrap()
    })
    .collect::<Vec<_>>();
    json!({"role":"user","content":"Compare these originals","image_inputs":images})
}

#[tokio::test]
async fn image_inputs_project_original_bytes_in_order_and_validate_at_transport_boundary() {
    let input = message();
    for profile in [
        Profile::OpenAi,
        Profile::OpenAiResponses,
        Profile::AnthropicMessages,
    ] {
        let selected = config(profile);
        let body = build_request(
            &selected,
            &[
                json!({"role":"system","content":"instructions"}),
                input.clone(),
            ],
            &[],
        )
        .unwrap();
        let content = match profile {
            Profile::OpenAi => &body["messages"][1]["content"],
            Profile::OpenAiResponses => &body["input"][0]["content"],
            Profile::AnthropicMessages => &body["messages"][0]["content"],
            _ => unreachable!(),
        };
        assert_eq!(content.as_array().unwrap().len(), 3);
        assert_eq!(content[0]["text"], input["content"]);
        for index in 0..2 {
            let inline: InlineImage =
                serde_json::from_value(input["image_inputs"][index].clone()).unwrap();
            assert_eq!(
                content[index + 1],
                match profile {
                    Profile::OpenAi => chat_block(&inline),
                    Profile::OpenAiResponses => responses_block(&inline),
                    Profile::AnthropicMessages => anthropic_block(&inline),
                    _ => unreachable!(),
                }
            );
        }
        let client = ChatClient::new(selected, "fixture-key".into()).unwrap();
        // A refused admission is reached only after canonical body validation.
        // No socket is opened by this test.
        let gate = || Err(ProviderError::admission_refused());
        let error = client
            .complete_with_admission(body, CancellationToken::new(), None, Some(&gate))
            .await
            .err()
            .unwrap();
        assert_eq!(error.code(), "model_admission_refused", "{profile:?}");
    }
}

#[test]
fn image_inputs_require_activation_user_role_valid_originals_and_bounded_history() {
    let original = message();
    for profile in [
        Profile::OpenAi,
        Profile::OpenAiResponses,
        Profile::AnthropicMessages,
    ] {
        let mut selected = config(profile);
        let system = json!({"role":"system","content":"instructions"});
        selected.vision_enabled = false;
        assert!(build_request(&selected, &[system.clone(), original.clone()], &[]).is_err());
        selected.vision_enabled = true;
        for role in ["system", "assistant", "tool"] {
            let mut changed = original.clone();
            changed["role"] = json!(role);
            assert!(build_request(&selected, &[system.clone(), changed], &[]).is_err());
        }
        for (key, value) in [
            ("width", json!(4)),
            ("media_type", json!("image/jpeg")),
            ("data_base64", json!("AA==")),
            ("url", json!("https://example.invalid/image.png")),
        ] {
            let mut changed = original.clone();
            changed["image_inputs"][0][key] = value;
            assert!(build_request(&selected, &[system.clone(), changed], &[]).is_err());
        }
        let mut changed = original.clone();
        changed["image_inputs"] = json!([]);
        assert!(build_request(&selected, &[system.clone(), changed], &[]).is_err());
        let mut changed = original.clone();
        changed["image_inputs"][0]["data_base64"] =
            json!("A".repeat(MAX_IMAGE_BYTES.div_ceil(3) * 4 + 1));
        assert!(build_request(&selected, &[system.clone(), changed], &[]).is_err());
        // Two valid images per input: reject a fifth/sixth image in the request,
        // including those from older turns, instead of dropping prior images.
        assert!(
            build_request(
                &selected,
                &[
                    system,
                    original.clone(),
                    json!({"role":"assistant","content":"first"}),
                    original.clone(),
                    json!({"role":"assistant","content":"second"}),
                    original.clone()
                ],
                &[]
            )
            .is_err()
        );
    }
    assert!(build_request(&config(Profile::DeepSeek), &[original], &[]).is_err());
}

#[test]
fn wire_images_reject_remote_urls_wrong_mime_unknown_fields_and_wrong_adapter() {
    let inline: InlineImage = serde_json::from_value(message()["image_inputs"][0].clone()).unwrap();
    for (profile, kind, block) in [
        (Profile::OpenAi, WireImage::Chat, chat_block(&inline)),
        (
            Profile::OpenAiResponses,
            WireImage::Responses,
            responses_block(&inline),
        ),
        (
            Profile::AnthropicMessages,
            WireImage::Anthropic,
            anthropic_block(&inline),
        ),
    ] {
        let selected = config(profile);
        let validate = |value: &Value| {
            validate_wire(
                &selected,
                value,
                match kind {
                    WireImage::Chat => WireImage::Chat,
                    WireImage::Responses => WireImage::Responses,
                    WireImage::Anthropic => WireImage::Anthropic,
                },
                &mut ImageBudget::default(),
            )
        };
        validate(&block).unwrap();
        let mut changed = block.clone();
        changed["unknown"] = json!(true);
        assert!(validate(&changed).is_err());
        let mut changed = block.clone();
        match profile {
            Profile::OpenAi => {
                changed["image_url"]["url"] = json!("https://example.invalid/image.png")
            }
            Profile::OpenAiResponses => changed["image_url"] = json!("file:///private.png"),
            Profile::AnthropicMessages => changed["source"]["type"] = json!("url"),
            _ => unreachable!(),
        }
        assert!(validate(&changed).is_err());
        let changed =
            serde_json::from_str::<Value>(&block.to_string().replace("image/png", "image/jpeg"))
                .unwrap();
        assert!(validate(&changed).is_err());
    }
}
