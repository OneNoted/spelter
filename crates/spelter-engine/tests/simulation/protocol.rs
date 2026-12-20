use super::*;
use std::io::Write;
use std::sync::OnceLock;

#[derive(Default)]
struct Stream {
    start: Option<Value>,
    events: Vec<Value>,
}

#[derive(Default)]
pub(super) struct Permission {
    global: bool,
    overrides: BTreeMap<String, bool>,
}

impl Permission {
    pub(super) fn new(global: bool, doc: &Document) -> Self {
        Self {
            global,
            overrides: doc
                .resources
                .iter()
                .filter_map(|r| Some((r.id.clone(), r.adopt?)))
                .collect(),
        }
    }
}

pub(super) struct Capture {
    probe: bool,
    initial: Durable,
    permission: Permission,
    naming: Naming,
    ids: BTreeMap<String, usize>,
    streams: BTreeMap<String, Stream>,
}

static FILE: OnceLock<Option<Mutex<std::fs::File>>> = OnceLock::new();

pub(super) fn begin(
    naming: Naming,
    initial: &Durable,
    permission: Permission,
    probe: bool,
) -> Option<Capture> {
    FILE.get_or_init(|| {
        std::env::var_os("SPELTER_EVENTS").map(|p| Mutex::new(std::fs::File::create(p).unwrap()))
    })
    .as_ref()?;
    Some(Capture {
        probe,
        initial: initial.clone(),
        permission,
        naming,
        ids: BTreeMap::new(),
        streams: BTreeMap::new(),
    })
}

impl Drop for Capture {
    fn drop(&mut self) {
        let file = FILE.get().unwrap().as_ref().unwrap();
        if self.streams.is_empty() {
            let initial = std::mem::take(&mut self.initial);
            for row in initial.rows.values() {
                self.start(&initial, row.id());
            }
            if self.streams.is_empty() {
                self.start(&initial, "");
            }
        }
        let traces: Vec<_> = self
            .streams
            .values()
            .map(|t| json!([t.start, t.events]))
            .collect();
        let line = format!("{}\ttrue\n", json!({"traces":traces,"probe":self.probe}));
        file.lock().unwrap().write_all(line.as_bytes()).unwrap();
    }
}

impl Capture {
    fn intern(&mut self, name: &str) -> usize {
        let n = self.ids.len();
        *self.ids.entry(name.to_string()).or_insert(n)
    }

    fn target(&mut self, i: Identity<'_>, region: u64) -> Value {
        let key = match self.naming {
            Naming::Engine => i.physical_name(),
            Naming::Fixed | Naming::Service => i.id.to_owned(),
            Naming::Region => regional_name(&i, region),
            Naming::Cloud => i.instance.to_owned(),
        };
        json!({"address":self.intern(&key),"owner":self.intern(i.instance)})
    }

    fn generations(&mut self, r: &Row) -> Vec<Value> {
        let current = r.current();
        let held = std::iter::once((
            current.instance(),
            current.naming_id(),
            &current.inputs().props,
        ))
        .chain(
            r.retired()
                .iter()
                .map(|o| (o.instance(), o.naming_id(), o.props())),
        );
        let held: Vec<_> = held.collect();
        held.into_iter()
            .map(|(instance, naming_id, props)| {
                self.target(
                    Identity {
                        stack: "sim",
                        stage: "sim",
                        id: r.id(),
                        instance,
                        naming_id,
                    },
                    number(props.get("region")).unwrap_or_default(),
                )
            })
            .collect()
    }

    fn row(&mut self, r: &Row) -> Value {
        let mut target = |instance: &str, naming_id: Option<&str>, props: &Sealed| {
            self.target(
                Identity {
                    stack: "sim",
                    stage: "sim",
                    id: r.id(),
                    instance,
                    naming_id,
                },
                number(props.get("region")).unwrap_or_default(),
            )
        };
        let c = r.current();
        let current = target(c.instance(), c.naming_id(), &c.inputs().props);
        let old = r
            .retired()
            .iter()
            .map(|o| {
                json!({
                    "name":target(o.instance(),o.naming_id(),o.props()),"first":o.delete_first(),"confirmed":o.attrs().is_some()
                })
            })
            .collect::<Vec<_>>();
        let status = match r.status() {
            Status::Live => json!("live"),
            Status::Pending(s) => json!(s),
        };
        json!({"id":self.intern(r.id()),"revision":self.intern(&c.inputs().write().to_string()),
               "current":current,"status":status,"old":old,"removal":r.on_removal(),"confirmed":c.attrs().is_some(),"protect":r.protect()})
    }

    fn start(&mut self, d: &Durable, id: &str) {
        if self.streams.contains_key(id) {
            return;
        }
        let r = d.rows.get(id);
        let row = r.map(|r| self.row(r));
        let mut cloud = vec![];
        for (addr, obj) in &d.cloud {
            let named = r.is_some_and(|r| names(r, &obj.instance));
            let key = if self.naming == Naming::Cloud {
                &obj.instance
            } else {
                addr
            };
            let kind = if !obj.parent.is_empty() && !(named && !obj.by_hand) {
                let parent = d.cloud.get(&obj.parent).map_or("", |p| p.instance.as_str());
                json!({"child":{"parent":{"address":self.intern(&obj.parent),"owner":self.intern(parent)}}})
            } else if obj.owner.is_empty() {
                json!("foreign")
            } else if !obj.stack.is_empty() {
                json!("claimed")
            } else if d.released.contains(addr) {
                json!("released")
            } else if obj.by_hand {
                json!("copy")
            } else if named {
                json!("managed")
            } else if d.rows.values().any(|other| names(other, &obj.instance)) {
                json!("held")
            } else {
                json!("managed")
            };
            cloud.push(json!({"name":{"address":self.intern(key),"owner":self.intern(&obj.instance)},"kind":kind}));
        }
        let mut parents = vec![];
        for other in d.rows.values().filter(|other| other.id() != id) {
            parents.extend(self.generations(other));
        }
        let start = json!({"row":row,"cloud":cloud,"deleted":null,"parents":parents});
        self.streams.insert(
            id.to_owned(),
            Stream {
                start: Some(start),
                events: vec![],
            },
        );
    }

    pub(super) fn call(&mut self, d: &Durable, i: Identity<'_>, region: u64, op: &str) {
        self.start(d, i.id);
        let name = self.target(i, region);
        let event = match op {
            "apply" => json!({"apply":{"name":name, "permission":{
                "global":self.permission.global, "resource": self.permission.overrides.get(i.id)
            }}}),
            "delete" => json!({"delete":{"name":name}}),
            _ => unreachable!(),
        };
        self.streams.get_mut(i.id).unwrap().events.push(event);
    }

    pub(super) fn save(&mut self, d: &Durable, id: &str, next: Option<&Row>) {
        if next
            .or(d.rows.get(id))
            .is_some_and(|r| r.kind() == spelter_core::ACTION)
        {
            return;
        }
        self.start(d, id);
        let row = next.map(|r| self.row(r));
        let prior = d.rows.get(id);
        let removed = prior.and_then(|r| {
            let old = self.row(r);
            let Some(n) = next else {
                return Some(old["current"].clone());
            };
            r.retired()
                .iter()
                .position(|o| {
                    o.instance() != n.current().instance()
                        && !n.retired().iter().any(|a| a.instance() == o.instance())
                })
                .map(|i| old["old"][i]["name"].clone())
        });
        let mut stream = self.streams.remove(id).unwrap();
        let event = match removed {
            Some(x) if prior.unwrap().retain() => json!({"release":{"name":x,"row":row}}),
            Some(x)
                if !stream
                    .events
                    .last()
                    .is_some_and(|e| e["delete"]["name"] == x) =>
            {
                json!({"abandon":{"name":x,"row":row}})
            }
            _ => json!({"save":{"row":row}}),
        };
        stream.events.push(event);
        self.streams.insert(next.map_or(id, Row::id).into(), stream);
    }

    pub(super) fn batch(&mut self, d: &Durable, rows: &BTreeMap<String, Row>) {
        for (id, r) in rows {
            if d.rows.get(id) == Some(r) {
                continue;
            }
            let prior = d
                .rows
                .values()
                .find(|prev| prev.current().instance() == r.current().instance());
            self.save(d, prior.map_or(id.as_str(), Row::id), Some(r));
        }
    }
}
