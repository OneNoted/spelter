// Wire adapter for Lifecycle.lean. Keep optional null distinct from None.
use super::*;
use serde_json::json;
use std::io::Write;

fn opaque<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap()
}

fn links(ls: &[InputLink]) -> Vec<Value> {
    ls.iter()
        .map(|l| {
            json!({
                "resource": l.source.resource,
                "rest": opaque(&(&l.pointer, &l.source.path, l.computed))
            })
        })
        .collect()
}

fn given(inputs: &Inputs<Seal>) -> String {
    opaque(&json!(inputs)["given"])
}

fn attempt(a: &Attempt) -> Value {
    json!({
        "key": a.instance, "version": a.version, "naming": a.naming_id,
        "provider": opaque(&a.provider), "destination": a.destination,
        "secrets": opaque(&a.secret_inputs), "props": opaque(&a.inputs.props),
        "given": given(&a.inputs), "attrs": a.attrs.as_ref().map(opaque),
        "upstream": a.upstream
    })
}

fn project(r: &Row) -> Value {
    let c = &r.current;
    let data = attempt(&Attempt {
        version: c.version,
        instance: c.instance.clone(),
        naming_id: c.naming_id.clone(),
        provider: c.provider.clone(),
        destination: c.destination.clone(),
        secret_inputs: c.secret_inputs.clone(),
        inputs: c.inputs.clone(),
        attrs: c.attrs.clone(),
        upstream: c.upstream.clone(),
    });
    let old: Vec<_> = r
        .retired
        .iter()
        .map(|x| {
            json!({
                "key": x.instance, "version": x.version, "naming": x.naming_id,
                "provider": opaque(&x.provider), "destination": x.destination,
                "props": opaque(&x.props), "attrs": x.attrs.as_ref().map(opaque),
                "upstream": x.upstream, "first": x.delete_first
            })
        })
        .collect();
    let status = match r.status {
        Status::Live => json!("live"),
        Status::Pending(s) => json!(s),
    };
    json!({
        "approval": r.approval, "defaultProvider": r.default_provider, "links": links(&r.links),
        "id": r.id, "kind": r.kind, "origin": r.origin, "status": status,
        "removal": r.on_removal, "protect": r.protect, "retired": old,
        "current": {"data":data, "encrypted": c.encrypted_attrs.as_ref().map(opaque),
                    "joined": (!c.permission_text.is_empty()).then(||opaque(&c.permission_text)),
                    "access": c.access.as_ref().map(opaque)}
    })
}

fn change(t: &Transition) -> Value {
    use Transition::*;
    let data = |r: &Recorded,
                i: &Inputs<Seal>,
                us: &[String],
                removal: OnRemoval,
                protect: bool| {
        json!({
            "defaultProvider":r.default_provider, "links": links(&r.links),
            "destination": r.destination, "secrets": opaque(&r.secret_inputs),
            "joined": (!r.permission_text.is_empty()).then(||opaque(&r.permission_text)),
            "props": opaque(&i.props), "given": given(i), "upstream":us, "removal":removal, "protect":protect
        })
    };
    match t {
        Rename { id } => json!({"rename":{"id":id}}),
        Upgrade {
            kind,
            version,
            props,
            links: ls,
        } => {
            json!({"upgrade":{"kind":kind,"version":version,"props":opaque(props),"links":links(ls)}})
        }
        UpgradeRetired {
            instance,
            version,
            props,
        } => json!({"upgradeRetired":{"key":instance,"version":version,"props":opaque(props)}}),
        Redirect { ids } => json!({"redirect":{"ids":ids.iter().collect::<Vec<_>>()}}),
        Checkpoint { approval } => json!({"checkpoint":{"approval":approval}}),
        Create {
            default_provider,
            id,
            kind,
            origin,
            on_removal,
            protect,
            generation,
        } => json!({"create":{
            "defaultProvider":default_provider,"id":id,"kind":kind,"origin":origin,"removal":on_removal,
            "protect":protect,"generation":attempt(generation)}}),
        Resume {
            delete_first,
            generation,
            on_removal,
            protect,
        } => {
            json!({"resume":{"first":delete_first,"generation":attempt(generation),"removal":on_removal,"protect":protect}})
        }
        Recreate {
            generation,
            on_removal,
            protect,
        } => {
            json!({"recreate":{"generation":attempt(generation),"removal":on_removal,"protect":protect}})
        }
        Update { upstream, protect } => json!({"update":{"upstream":upstream,"protect":protect}}),
        Replace {
            generation,
            delete_first,
            on_removal,
        } => {
            json!({"replace":{"generation":attempt(generation),"first":delete_first,"removal":on_removal}})
        }
        Confirm {
            recorded,
            access,
            inputs,
            encrypted_attrs,
            attrs,
            upstream,
            on_removal,
            protect,
        } => json!({"confirm":{
            "recorded":data(recorded,inputs,upstream,*on_removal,*protect),
            "encrypted":encrypted_attrs.as_ref().map(opaque),"access":access.as_ref().map(opaque),"attrs":opaque(attrs)}}),
        Record {
            recorded,
            inputs,
            upstream,
            on_removal,
            protect,
        } => json!({"record":{"recorded":data(recorded,inputs,upstream,*on_removal,*protect)}}),
        Drop { instance } => json!({"drop":{"key":instance}}),
        Delete => json!("delete"),
        Forget => json!("forget"),
    }
}

pub(super) fn observe(row: Option<&Row>, t: &Transition, result: &Result<Option<Row>>) {
    static FILE: std::sync::OnceLock<Option<Mutex<std::fs::File>>> = std::sync::OnceLock::new();
    let Some(file) = FILE.get_or_init(|| {
        std::env::var_os("SPELTER_TRIPLES")
            .map(|path| Mutex::new(std::fs::File::create(path).unwrap()))
    }) else {
        return;
    };
    let expected = match result {
        Err(_) => json!("error"),
        Ok(None) => json!("absent"),
        Ok(Some(r)) => json!({"saved":{"row":project(r)}}),
    };
    let line = format!("{}\t{}\n", json!([row.map(project), change(t)]), expected);
    file.lock().unwrap().write_all(line.as_bytes()).unwrap();
}
