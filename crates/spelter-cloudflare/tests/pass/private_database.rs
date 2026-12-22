use spelter::prelude::*;
use spelter_cloudflare::hyperdrive::{Config, Origin};
use spelter_cloudflare::private::Postgres;
use spelter_cloudflare::tunnel::Tunnel;

spelter::secret! {
    pub DbPassword = "NOTES_DB_PASSWORD";
}

declare! {
    pub Office: Tunnel = Tunnel::new("Office").name("office");
    pub Db: Postgres = |cx: &Scope| {
        Postgres::new("Db", "db.internal", &cx.resolve::<Office>().id)
    };
    pub Notes: Config = |cx: &Scope| {
        Config::new("Notes", Origin::private(&cx.resolve::<Db>(), "notes", "app"), DbPassword)
    };
}

fn main() {}
