use spelter::Result;
use spelter_cloudflare::durable::{self, State};

pub struct NotAsync;

#[durable::object]
impl durable::Object for NotAsync {
    const CLASS: &'static str = "NotAsync";
    type Given = ();

    async fn start(_: State, _: &()) -> Result<Self> {
        Ok(NotAsync)
    }

    #[call]
    pub fn say(&self, _: &(), line: String) -> Result<u64> {
        Ok(line.len() as u64)
    }
}

pub struct ByValue;

#[durable::object]
impl durable::Object for ByValue {
    const CLASS: &'static str = "ByValue";
    type Given = ();

    async fn start(_: State, _: &()) -> Result<Self> {
        Ok(ByValue)
    }

    #[call]
    pub async fn say(self, _: &()) -> Result<u64> {
        Ok(1)
    }
}

pub struct Mutable;

#[durable::object]
impl durable::Object for Mutable {
    const CLASS: &'static str = "Mutable";
    type Given = ();

    async fn start(_: State, _: &()) -> Result<Self> {
        Ok(Mutable)
    }

    #[call]
    pub async fn say(&mut self, _: &()) -> Result<u64> {
        Ok(1)
    }
}

pub struct NoGiven;

#[durable::object]
impl durable::Object for NoGiven {
    const CLASS: &'static str = "NoGiven";
    type Given = ();

    async fn start(_: State, _: &()) -> Result<Self> {
        Ok(NoGiven)
    }

    #[call]
    pub async fn say(&self, line: String) -> Result<u64> {
        Ok(line.len() as u64)
    }
}

pub struct BorrowedArgument;

#[durable::object]
impl durable::Object for BorrowedArgument {
    const CLASS: &'static str = "BorrowedArgument";
    type Given = ();

    async fn start(_: State, _: &()) -> Result<Self> {
        Ok(BorrowedArgument)
    }

    #[call]
    pub async fn say(&self, _: &(), line: &str) -> Result<u64> {
        Ok(line.len() as u64)
    }
}

pub struct NoResult;

#[durable::object]
impl durable::Object for NoResult {
    const CLASS: &'static str = "NoResult";
    type Given = ();

    async fn start(_: State, _: &()) -> Result<Self> {
        Ok(NoResult)
    }

    #[call]
    pub async fn say(&self, _: &()) -> Vec<String> {
        Vec::new()
    }
}

pub struct Nothing;

#[durable::object]
impl durable::Object for Nothing {
    const CLASS: &'static str = "Nothing";
    type Given = ();

    async fn start(_: State, _: &()) -> Result<Self> {
        Ok(Nothing)
    }

    #[call]
    pub async fn say(&self, _: &()) {}
}

pub struct BorrowedAnswer;

#[durable::object]
impl durable::Object for BorrowedAnswer {
    const CLASS: &'static str = "BorrowedAnswer";
    type Given = ();

    async fn start(_: State, _: &()) -> Result<Self> {
        Ok(BorrowedAnswer)
    }

    #[call]
    pub async fn say(&self, _: &()) -> Result<&str> {
        Ok("")
    }
}

pub struct Generic;

#[durable::object]
impl durable::Object for Generic {
    const CLASS: &'static str = "Generic";
    type Given = ();

    async fn start(_: State, _: &()) -> Result<Self> {
        Ok(Generic)
    }

    #[call]
    pub async fn say<T>(&self, _: &(), line: T) -> Result<u64> {
        Ok(1)
    }
}

pub struct NamedFetch;

#[durable::object]
impl durable::Object for NamedFetch {
    const CLASS: &'static str = "NamedFetch";
    type Given = ();

    async fn start(_: State, _: &()) -> Result<Self> {
        Ok(NamedFetch)
    }

    #[call]
    pub async fn fetch(&self, _: &()) -> Result<u64> {
        Ok(1)
    }
}

pub struct NamedId;

#[durable::object]
impl durable::Object for NamedId {
    const CLASS: &'static str = "NamedId";
    type Given = ();

    async fn start(_: State, _: &()) -> Result<Self> {
        Ok(NamedId)
    }

    #[call]
    pub async fn id(&self, _: &()) -> Result<u64> {
        Ok(1)
    }
}

pub struct Mixed;

#[durable::object]
impl durable::Object for Mixed {
    const CLASS: &'static str = "Mixed";
    type Given = ();

    async fn start(_: State, _: &()) -> Result<Self> {
        Ok(Mixed)
    }

    #[call]
    pub async fn say(&self, _: &()) -> Result<u64> {
        Ok(1)
    }

    #[call]
    async fn said(&self, _: &()) -> Result<u64> {
        Ok(1)
    }
}

pub struct Silent;

#[durable::object]
impl durable::Object for Silent {
    const CLASS: &'static str = "Silent";
    type Given = ();

    async fn start(_: State, _: &()) -> Result<Self> {
        Ok(Silent)
    }
}

pub struct Inherent;

#[durable::object]
impl Inherent {
    #[call]
    pub async fn say(&self, _: &()) -> Result<u64> {
        Ok(1)
    }
}

pub struct Argued;

#[durable::object]
impl durable::Object for Argued {
    const CLASS: &'static str = "Argued";
    type Given = ();

    async fn start(_: State, _: &()) -> Result<Self> {
        Ok(Argued)
    }

    #[call(name)]
    pub async fn say(&self, _: &()) -> Result<u64> {
        Ok(1)
    }
}

fn main() {}
