//! Project actual writes at the state and provider boundaries. One file line
//! per affected resource per lock. Intern names within a deploy. No hashing.
use super::*;
use std::io::Write;
use std::sync::OnceLock;

#[derive(Default)]
struct Stream {
    start: Option<Value>,
    events: Vec<Value>,
}

pub(super) struct Capture {
    naming: Naming,
    ids: BTreeMap<String, usize>,
    streams: BTreeMap<String, Stream>,
}

static FILE: OnceLock<Option<Mutex<std::fs::File>>> = OnceLock::new();

pub(super) fn begin(naming: Naming) -> Option<Capture> {
    FILE.get_or_init(|| {
        std::env::var_os("SPELTER_EVENTS").map(|p| Mutex::new(std::fs::File::create(p).unwrap()))
    })
    .as_ref()?;
    Some(Capture {
        naming,
        ids: BTreeMap::new(),
        streams: BTreeMap::new(),
    })
}

impl Drop for Capture {
    fn drop(&mut self) {
        let file = FILE.get().unwrap().as_ref().unwrap();
        for t in self.streams.values() {
            if !t.events.is_empty() {
                let line = format!("{}\ttrue\n", json!({"trace":[t.start,t.events]}));
                file.lock().unwrap().write_all(line.as_bytes()).unwrap();
            }
        }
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
            Naming::Fixed => i.id.to_owned(),
            Naming::Region => regional_name(&i, region),
            // The tag uniquely addresses the generated object even before
            // there is a provider reply containing its cloud-assigned key.
            Naming::Cloud => i.instance.to_owned(),
        };
        json!({"address":self.intern(&key),"owner":self.intern(i.instance)})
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
                    "name":target(o.instance(),o.naming_id(),o.props()),"first":o.delete_first()
                })
            })
            .collect::<Vec<_>>();
        let status = match r.status() {
            Status::Live => json!("live"),
            Status::Pending(s) => json!(s),
        };
        json!({"id":self.intern(r.id()),"revision":self.intern(&c.inputs().write().to_string()),
               "current":current,"status":status,"old":old,"retain":r.retain(),"protect":r.protect()})
    }

    fn start(&mut self, d: &Durable, id: &str) {
        if self.streams.contains_key(id) {
            return;
        }
        let r = d.rows.get(id);
        let row = r.map(|r| self.row(r));
        let mut cloud = vec![];
        for (addr, obj) in &d.cloud {
            let named = r.is_some_and(|r| {
                r.current().instance() == obj.instance
                    || r.retired().iter().any(|o| o.instance() == obj.instance)
            });
            if !named && obj.owner != id && !obj.owner.is_empty() {
                continue;
            }
            let key = if self.naming == Naming::Cloud {
                &obj.instance
            } else {
                addr
            };
            let kind = if obj.owner.is_empty() {
                "foreign"
            } else if named {
                "managed"
            } else {
                "released"
            };
            cloud.push(json!({"name":{"address":self.intern(key),"owner":self.intern(&obj.instance)},"kind":kind}));
        }
        let start = json!({"row":row,"cloud":cloud,"deleted":null});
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
        self.streams
            .get_mut(i.id)
            .unwrap()
            .events
            .push(json!({(op):{"name":name}}));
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
        let release = prior.filter(|r| r.retain()).and_then(|r| {
            let old = self.row(r);
            let Some(n) = next else {
                return Some(old["current"].clone());
            };
            // Reinstating an old name cancels cleanup. Only a genuine Drop
            // removes its identity from both current and retired positions.
            r.retired()
                .iter()
                .position(|o| {
                    o.instance() != n.current().instance()
                        && !n.retired().iter().any(|a| a.instance() == o.instance())
                })
                .map(|i| old["old"][i]["name"].clone())
        });
        let event = match release {
            Some(x) => json!({"release":{"name":x,"row":row}}),
            None => json!({"save":{"row":row}}),
        };
        let mut stream = self.streams.remove(id).unwrap();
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
