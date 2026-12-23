use bytes::Bytes;
use http::Request;
use percent_encoding::utf8_percent_encode;
use serde_json::Value;
use spelter::{Apply, Delete, Error, ErrorKind, Found, Observe, Provider, Resource, Result};

use super::wire::opened;
use super::{Model, ModelAttrs, ModelProps};
use crate::Aws;
use crate::again::{SEGMENT, read};
use crate::aws::direct::Direct;

struct Way {
    through: String,
    to: ModelAttrs,
}

async fn get(client: &Direct, path: &str) -> Result<Value> {
    let address = format!("https://bedrock.{}.amazonaws.com{path}", client.region);
    let request = Request::get(address).body(Bytes::new());
    let request = request.map_err(|error| Error::invalid(error.to_string()))?;
    let answer = read(opened(client, request).await?).await?;
    Ok(serde_json::from_slice(&answer)?)
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn listed(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

// https://docs.aws.amazon.com/bedrock/latest/APIReference/API_ListInferenceProfiles.html
async fn profiles(client: &Direct, model: &str) -> Result<Vec<Way>> {
    let mut ways = Vec::new();
    let mut next = String::new();
    loop {
        let path = format!("/inference-profiles?maxResults=1000{next}&type=SYSTEM_DEFINED");
        let page = get(client, &path).await?;
        for profile in listed(&page["inferenceProfileSummaries"]) {
            let id = text(&profile["inferenceProfileId"]);
            if let Some((through, named)) = id.split_once('.')
                && named == model
            {
                let models = listed(&profile["models"]).map(|model| &model["modelArn"]);
                let arns = std::iter::once(&profile["inferenceProfileArn"]).chain(models);
                let arns = arns.map(text).collect();
                let through = through.to_owned();
                let to = ModelAttrs { id, arns };
                ways.push(Way { through, to });
            }
        }
        let Some(token) = page["nextToken"].as_str() else {
            return Ok(ways);
        };
        next = format!("&nextToken={}", utf8_percent_encode(token, SEGMENT));
    }
}

fn narrowest(props: &ModelProps, region: &str, ways: Vec<Way>) -> Result<ModelAttrs> {
    let model = &props.model;
    let choices: Vec<String> = ways
        .iter()
        .map(|way| format!("`.through(\"{}\")`", way.through))
        .collect();
    let mut fitting = ways.into_iter().filter(|way| match &props.through {
        Some(wanted) => way.through == *wanted,
        None => way.through != "global",
    });
    match (fitting.next(), fitting.next()) {
        (Some(way), None) => Ok(way.to),
        _ if choices.is_empty() => Err(Error::invalid(format!(
            "Bedrock does not answer for {model} from {region}"
        ))),
        _ => Err(Error::invalid(format!(
            "choose which regions may answer for {model}: from {region} there is {}",
            choices.join(" or ")
        ))),
    }
}

fn answered_in(arns: &[String], here: &str) -> Option<String> {
    let models = arns
        .iter()
        .filter(|arn| arn.contains("::foundation-model/"));
    let regions: Vec<&str> = models.filter_map(|arn| arn.split(':').nth(3)).collect();
    match regions[..] {
        [only] if only == here => None,
        _ if regions.contains(&"") => Some("any commercial AWS region may answer".to_owned()),
        _ => Some(format!("answered in {}", regions.join(", "))),
    }
}

// https://docs.aws.amazon.com/bedrock/latest/userguide/model-access.html
fn terms(model: &str, availability: Result<Value>) -> Option<String> {
    let status = availability.map(|known| text(&known["agreementAvailability"]["status"]));
    match status.as_deref() {
        Ok("AVAILABLE") => None,
        Ok("NOT_AVAILABLE") => Some(format!(
            "nobody has accepted the terms of {model} for this account, and AWS refuses calls until somebody has asked it something in the playground: https://console.aws.amazon.com/bedrock/home"
        )),
        Ok(status) => Some(format!(
            "AWS refuses calls until this account's agreement for {model} is AVAILABLE, and it is {status}"
        )),
        Err(error) => Some(format!(
            "Spelter could not see whether this account has accepted the terms of {model}: {error}"
        )),
    }
}

impl Provider<Model> for Aws {
    fn describe(&self, _: &spelter::Inspection<'_>) -> spelter::Description {
        spelter::Description::bindings_only()
    }

    async fn destination(&self) -> Result<Option<String>> {
        self.destination_id().await
    }

    fn physical_key(&self, _: spelter::Identity<'_>, props: &ModelProps) -> Result<String> {
        Ok(props.model.clone())
    }

    async fn observe(&self, request: Observe<'_, Model>) -> Result<Option<Found<ModelAttrs>>> {
        let model = &request.props.model;
        let client = Direct::new(self.config().await)?;
        let region = &client.region;
        let here = ModelAttrs {
            id: model.clone(),
            arns: vec![format!(
                "arn:aws:bedrock:{region}::foundation-model/{model}"
            )],
        };
        if self.local {
            return Ok(Some(Found::new(here, Default::default())));
        }
        let named = utf8_percent_encode(model, SEGMENT);
        let (known, terms_of) = (
            format!("/foundation-models/{named}"),
            format!("/foundation-model-availability/{named}"),
        );
        let (known, ways, availability) = spelter::futures::join!(
            get(&client, &known),
            profiles(&client, model),
            get(&client, &terms_of),
        );
        let known = known.map_err(|error| match error.kind() {
            ErrorKind::NotFound | ErrorKind::Invalid => Error::invalid(format!(
                "Bedrock has no model {model} in {region} ({error}). Give the model's own ID, without `eu.` or `global.` before it"
            )),
            _ => error,
        })?;
        let known = &known["modelDetails"];
        let mut on_demand = listed(&known["inferenceTypesSupported"]);
        let attrs = match on_demand.any(|how| how == "ON_DEMAND") && request.props.through.is_none()
        {
            true => ModelAttrs {
                arns: vec![text(&known["modelArn"])],
                ..here
            },
            false => narrowest(request.props, region, ways?)?,
        };
        let notes = answered_in(&attrs.arns, region).into_iter();
        let notes = notes.chain(terms(model, availability));
        let found = Found::new(attrs, Default::default());
        Ok(Some(notes.fold(found, Found::note)))
    }

    async fn apply(&self, _: Apply<'_, Model>) -> Result<ModelAttrs> {
        Err(only_looked_up())
    }

    async fn delete(&self, _: Delete<'_, Model>) -> Result<()> {
        Err(only_looked_up())
    }
}

fn only_looked_up() -> Error {
    Error::invalid(format!(
        "Spelter does not create {}; declare it with `cx.lookup`",
        Model::TYPE
    ))
}
