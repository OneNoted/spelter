//! Build a local service graph from one public Worker. Every binding comes
//! from a field of the handler that will receive it.
use std::collections::BTreeMap;

use spelter::{App, Artifact, Error, Input, Output, Result, Scope, Stack, outputs};
use spelter_worker::Source;

use super::{Worker, WorkerBuild, Wrangler, contract::Contract};

impl Wrangler {
    /// A complete local stack starting at one public Worker.
    pub fn app<W: spelter_worker::Worker>(stack: &str) -> App {
        Stack::new(stack)
            .provide_local(Wrangler)
            .program(|cx| async move {
                let configs = Self::configs::<W>(&cx)?;
                Ok(outputs! { configs: configs })
            })
    }

    /// Declare the entry Worker and its transitive service dependencies.
    /// The configs are in Wrangler order, with the public Worker first.
    pub fn configs<W: spelter_worker::Worker>(cx: &Scope) -> Result<Input<Vec<String>>> {
        let local = cx.local();
        let mut sources = Vec::new();
        visit(&W::SOURCE, &mut BTreeMap::new(), &mut sources)?;
        let builds = modules(sources.clone());
        let configs = sources
            .into_iter()
            .map(|source| declare(&local, source, &builds))
            .collect::<Result<Vec<_>>>()?;
        Ok(Input::list(configs))
    }
}

fn visit(
    source: &'static Source,
    seen: &mut BTreeMap<&'static str, &'static Source>,
    ordered: &mut Vec<&'static Source>,
) -> Result<()> {
    if let Some(prior) = seen.insert(source.name, source) {
        if prior.contract != source.contract || prior.directory != source.directory {
            return Err(Error::invalid(format!(
                "two Workers have the name {}",
                source.name
            )));
        }
        return Ok(());
    }
    ordered.push(source);
    for (_, service) in source.services {
        visit(service, seen, ordered)?;
    }
    Ok(())
}

// Service calls order deployment, but each crate can be built independently.
// Share this one computation across the graph so every module is checked
// before Wrangler receives a configuration.
fn modules(sources: Vec<&'static Source>) -> Output<BTreeMap<String, Artifact>> {
    Output::compute(move || {
        let sources = sources.clone();
        async move {
            let mut builds = tokio::task::JoinSet::new();
            for source in sources {
                builds.spawn_blocking(move || {
                    let contract = Contract::parse(source.contract)?;
                    let bundle = WorkerBuild::rust()
                        .cwd(source.directory)
                        .local(&contract)
                        .modules()?;
                    Contract::read(&bundle)?.check(&contract)?;
                    Ok::<_, Error>((source.name.to_owned(), bundle))
                });
            }
            let mut modules = BTreeMap::new();
            while let Some(build) = builds.join_next().await {
                let (name, bundle) = build??;
                modules.insert(name, bundle);
            }
            Ok(modules)
        }
    })
}

fn declare(
    cx: &Scope,
    source: &'static Source,
    builds: &Output<BTreeMap<String, Artifact>>,
) -> Result<Output<String>> {
    let contract = Contract::parse(source.contract)?;
    let mut kv = Vec::new();
    let mut queues = Vec::new();
    let mut databases = Vec::new();
    let mut buckets = Vec::new();
    let mut producers = Vec::new();
    let mut services = BTreeMap::new();
    for field in &contract.fields {
        match field.kind.as_str() {
            "Ai" | "AiSearch" | "Vectorize" => {} // The dev entry point supplies these locally.
            "Kv" => kv.push(field.name.clone()),
            "D1" => databases.push(field.name.clone()),
            "Bucket" => buckets.push(field.name.clone()),
            "Queue" => producers.push(field.name.clone()),
            "QueueConsumer" => queues.push(field.name.clone()),
            "Service" => {
                let (_, api) = source
                    .services
                    .iter()
                    .find(|(name, _)| *name == field.name)
                    .ok_or_else(|| {
                        Error::invalid(format!(
                            "select a local Worker for {} with #[binding(service = ...)]",
                            field.name
                        ))
                    })?;
                let target = cx.reference::<Worker>(api.name);
                services.insert(field.name.clone(), target.name.clone());
            }
            _ => {
                return Err(Error::invalid(format!(
                    "cannot infer a local {} binding for {}.{}",
                    field.kind, source.name, field.name
                )));
            }
        }
    }
    let modules =
        builds.map(move |mut builds| builds.remove(source.name).expect("one bundle per Worker"));
    let worker = Worker::new(source.name, modules, "2026-10-01")
        .kv(kv)
        .databases(databases)
        .buckets(buckets)
        .producers(producers)
        .queues(queues)
        .services(services);
    Ok(cx.add(worker).config.clone())
}
