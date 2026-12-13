//! Typed reads of another deployed stack. Neither a reference nor its
//! outputs register an owned resource in the consumer.

use crate::value::Later;
use crate::{Attrs, Output, Resource};
use spelter_core::{External, Source, Tree};
use std::sync::Arc;

/// A deployed stack and stage in the same state store.
#[derive(Clone, Debug)]
pub struct StackRef {
    stack: String,
    stage: String,
}

impl StackRef {
    /// Select a stack and stage explicitly, independent of the consumer's stage.
    pub fn new(stack: impl Into<String>, stage: impl Into<String>) -> Self {
        Self {
            stack: stack.into(),
            stage: stage.into(),
        }
    }

    fn read<T>(&self, source: Source) -> Output<T> {
        Output::from_pending(Arc::new(Tree::Leaf(Later::External(External {
            stack: self.stack.clone(),
            stage: self.stage.clone(),
            source,
        }))))
    }

    /// Read a named export with the type expected by the consumer.
    pub fn output<T>(&self, name: impl Into<String>) -> Output<T> {
        self.read(Source::Output(name.into()))
    }

    /// Read the last confirmed attributes of a managed resource.
    pub fn resource<R: Resource>(&self, id: impl Into<String>) -> <R::Attrs as Attrs>::Outputs {
        R::Attrs::outputs(&self.read(Source::Resource {
            id: id.into(),
            kind: R::TYPE.to_string(),
        }))
    }
}
