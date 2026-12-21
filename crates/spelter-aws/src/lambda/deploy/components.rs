use super::{
    Aws, Error, Identity, Result, code, describe, function_name, is_missing, secrets_parameter,
};
use crate::ownership::INSTANCE;
use aws_sdk_lambda::operation::get_function::GetFunctionOutput;
use aws_sdk_lambda::types::FunctionConfiguration;
use aws_sdk_ssm::types::ResourceTypeForTagging;
use spelter::{Evidence, Mark, Marks};

/// A function, its execution role and its secrets parameter, as found, and
/// what each one found says about who holds it, function first.
pub(super) struct Components {
    pub function: Option<FunctionConfiguration>,
    pub role: Option<String>,
    pub parameter: bool,
    found: Vec<(Evidence, String)>,
}

type Tagged<T> = Option<(T, Option<String>)>;

impl Components {
    /// Read all three. Fails only when one cannot be read, never because
    /// of whom one belongs to.
    pub async fn read(aws: &Aws, id: Identity<'_>) -> Result<Self> {
        let config = aws.config().await;
        let name = function_name(&id);
        let secrets = secrets_parameter(&name);
        let (function, role, parameter) = tokio::try_join!(
            function(config, &name),
            role(config, &name),
            parameter(config, &secrets),
        )?;
        let found = [
            (format!("function {name}"), function.as_ref().map(|f| &f.1)),
            (format!("role {name}"), role.as_ref().map(|r| &r.1)),
            (
                format!("parameter {secrets}"),
                parameter.as_ref().map(|p| &p.1),
            ),
        ];
        let found = found
            .into_iter()
            .filter_map(|(what, instance)| Some((seen(&what, instance?.as_deref()), what)));
        Ok(Self {
            found: found.collect(),
            function: function.map(|(function, _)| function),
            role: role.map(|(role, _)| role),
            parameter: parameter.is_some(),
        })
    }

    /// What the function is judged by, for the generation `instance`: the
    /// marks of the first of its objects not marked for it, or else the
    /// function's own.
    pub fn evidence(&self, instance: &str) -> Option<Evidence> {
        let (first, _) = self.found.first()?;
        let other = |(e, _): &&(Evidence, String)| e.mark.instance.as_deref() != Some(instance);
        let differs = self.found.iter().find(other);
        Some(differs.map_or(first, |(e, _)| e).clone())
    }

    /// Refuse, naming the object, unless `may_write` allows a write to
    /// every object found.
    pub fn check(&self, may_write: impl Fn(&Evidence) -> bool) -> Result<()> {
        let Some((evidence, what)) = self.found.iter().find(|(evidence, _)| !may_write(evidence))
        else {
            return Ok(());
        };
        let held = match &evidence.mark.instance {
            Some(other) => format!("its {INSTANCE} tag names {other}"),
            None => format!("it has no {INSTANCE} tag"),
        };
        Err(conflict(&format!("{what}: {held}")))
    }
}

/// Spelter tags each of these with the instance it was made for and no
/// other mark, and never takes one over, with adoption or without.
fn seen(what: &str, instance: Option<&str>) -> Evidence {
    Evidence {
        mark: Mark {
            instance: instance.map(str::to_owned),
            ..Mark::default()
        },
        writes: Marks {
            instance: true,
            ..Marks::NONE
        },
        never_taken: Some(format!("the owner of {what}")),
        ..Evidence::default()
    }
}

fn conflict(what: &str) -> Error {
    Error::conflict(format!(
        "cannot confirm ownership of {what}. Check the {INSTANCE} tag and permissions to read tags"
    ))
}

async fn function(
    config: &aws_config::SdkConfig,
    name: &str,
) -> Result<Tagged<FunctionConfiguration>> {
    let lambda = aws_sdk_lambda::Client::new(config);
    match lambda.get_function().function_name(name).send().await {
        Ok(found) => function_found(name, found).map(Some),
        Err(error) if is_missing(&error) => Ok(None),
        Err(error) => Err(describe(&error).context(format!("looking up function {name}"))),
    }
}

/// Lambda leaves a function's tags out when the caller may not list them
/// (<https://docs.aws.amazon.com/lambda/latest/api/API_GetFunction.html>).
fn function_found(
    name: &str,
    found: GetFunctionOutput,
) -> Result<(FunctionConfiguration, Option<String>)> {
    if found.tags_error().is_some() {
        return Err(conflict(&format!("function {name}")));
    }
    let instance = found.tags().and_then(|t| t.get(INSTANCE)).cloned();
    let configuration = found
        .configuration
        .ok_or_else(|| Error::invalid("missing Lambda configuration"))?;
    Ok((configuration, instance))
}

async fn role(config: &aws_config::SdkConfig, name: &str) -> Result<Tagged<String>> {
    let iam = aws_sdk_iam::Client::new(config);
    let response = match iam.get_role().role_name(name).send().await {
        Ok(found) => found,
        Err(error) if is_missing(&error) => return Ok(None),
        Err(error) => return Err(describe(&error).context(format!("looking up role {name}"))),
    };
    let role = response
        .role()
        .ok_or_else(|| Error::invalid("IAM omitted the role"))?;
    let instance = role.tags().iter().find(|t| t.key() == INSTANCE);
    Ok(Some((
        role.arn().into(),
        instance.map(|t| t.value().into()),
    )))
}

async fn parameter(config: &aws_config::SdkConfig, parameter: &str) -> Result<Tagged<()>> {
    let ssm = aws_sdk_ssm::Client::new(config);
    let response = match ssm
        .list_tags_for_resource()
        .resource_type(ResourceTypeForTagging::Parameter)
        .resource_id(parameter)
        .send()
        .await
    {
        Ok(found) => found,
        Err(error) if is_missing(&error) || code(&error) == Some("InvalidResourceId") => {
            return Ok(None);
        }
        Err(error) => {
            return Err(describe(&error).context(format!("checking ownership of {parameter}")));
        }
    };
    let instance = response.tag_list().iter().find(|t| t.key() == INSTANCE);
    Ok(Some(((), instance.map(|t| t.value().into()))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use spelter::{Verdict, judge, may_write};

    const ME: Identity<'static> = Identity {
        stack: "notes",
        stage: "test",
        id: "Api",
        instance: "i1",
        naming_id: None,
    };

    #[test]
    fn every_object_of_a_function_is_judged_by_one_rule() {
        for what in ["function api", "role api", "parameter /spelter/api/secrets"] {
            let held = Verdict::Claimed(format!("the owner of {what}"));
            for confirmed in [false, true] {
                let verdict = |instance| judge(&seen(what, instance), ME, confirmed, None).verdict;
                assert_eq!(verdict(Some("i1")), Verdict::Ours, "{what}");
                assert_eq!(verdict(Some("i2")), held, "{what}");
                assert_eq!(verdict(None), held, "{what}");
                let (ours, theirs) = (seen(what, Some("i1")), seen(what, Some("i2")));
                assert!(!may_write(&theirs, None, ME, confirmed, None));
                assert!(!may_write(&theirs, Some(&ours), ME, confirmed, None));
            }
        }
        let tags_error = aws_sdk_lambda::types::TagsError::builder()
            .error_code("AccessDeniedException")
            .message("not allowed to list tags")
            .build()
            .unwrap();
        let unreadable = GetFunctionOutput::builder()
            .configuration(FunctionConfiguration::builder().build())
            .tags_error(tags_error)
            .build();
        let refused = function_found("api", unreadable).err().unwrap();
        assert_eq!(
            refused.to_string(),
            "cannot confirm ownership of function api. Check the spelter:instance tag and permissions to read tags"
        );
    }

    #[test]
    fn a_function_is_judged_by_the_first_of_its_objects_marked_for_another() {
        let parts = |found: &[(&str, Option<&str>)]| Components {
            function: None,
            role: None,
            parameter: false,
            found: found
                .iter()
                .map(|(what, instance)| (seen(what, *instance), (*what).to_owned()))
                .collect(),
        };
        let ours = |evidence: &Evidence| judge(evidence, ME, true, None).verdict == Verdict::Ours;
        let all = parts(&[("function api", Some("i1")), ("role api", Some("i1"))]);
        assert!(all.evidence(ME.instance).is_some_and(|e| ours(&e)));
        assert!(all.check(ours).is_ok());
        let judged = |parts: &Components| {
            judge(&parts.evidence(ME.instance).unwrap(), ME, true, None).verdict
        };
        let role = parts(&[("function api", Some("i1")), ("role api", Some("i2"))]);
        let held = |what: &str| Verdict::Claimed(format!("the owner of {what}"));
        assert_eq!(judged(&role), held("role api"));
        let function = parts(&[("function api", Some("i2")), ("role api", Some("i1"))]);
        assert_eq!(judged(&function), held("function api"));
        let untagged = parts(&[("function api", Some("i1")), ("role api", None)]);
        assert_eq!(judged(&untagged), held("role api"));
        let refused = role.check(ours).unwrap_err().to_string();
        assert!(
            refused.starts_with(
                "cannot confirm ownership of role api: its spelter:instance tag names i2."
            ),
            "{refused}"
        );
        let parameter = parts(&[("role api", Some("i1")), ("parameter /s", None)]);
        let refused = parameter.check(ours).unwrap_err().to_string();
        assert!(
            refused.starts_with(
                "cannot confirm ownership of parameter /s: it has no spelter:instance tag."
            ),
            "{refused}"
        );
        assert!(parts(&[]).evidence(ME.instance).is_none());
    }
}
