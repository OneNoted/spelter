//! CloudWatch Logs.

#[cfg(not(spelter_function))]
mod deploy;

#[cfg(not(spelter_function))]
pub(crate) use deploy::{delete_unclaimed, find};

use crate::aws::Aws;

/// What a log group reports.
#[spelter::attrs]
pub struct GroupAttrs {
    /// The group's name.
    pub name: String,
    /// The group's ARN, without the `:*` that names its streams.
    pub arn: String,
    /// Days its events are kept, or `None` for ever.
    pub retention: Option<u32>,
}

/// A CloudWatch Logs log group. Deleting it deletes its events.
///
/// Every [`lambda::Function`](crate::lambda::Function) declares its own,
/// `/aws/lambda/FUNCTION`, with the function's ID followed by `Logs`. It
/// follows its function: its removal policy, protection and renames are the
/// function's, so a retained function keeps its logs and a function that is
/// destroyed or replaced takes its log history with it. Set its retention
/// with the function's `log_retention`.
///
/// A group is this stack's by evidence, never by its name alone:
///
/// - It carries this instance's tag.
/// - It carries no instance tag and was applied as this instance's
///   before. A group that is not a function's must then still carry this
///   stack's, stage's and resource's tags.
/// - Its function's deploy made it a moment before, and tagged it as made
///   for that function. Its resource then creates it, as its plan said, by
///   taking it over.
/// - It has no tags at all and is under the name of a function that this
///   stack and stage deployed: the group Lambda made for that function
///   before the group was a resource.
///
/// Any other group of the same name is someone else's: one tagged by
/// another instance, even under the name of this stack's function, one
/// made for another function, and one that carries only tags a person
/// put there. Someone else's group is taken over only when adoption is
/// asked for, and nothing deletes it when its function goes.
#[spelter::resource("AWS.Logs.LogGroup", attrs = GroupAttrs, provider = Aws)]
pub struct Group {
    /// The group's name. Changing it replaces the group.
    #[prop(required, immutable)]
    pub name: String,
    /// Days to keep events: one of [`RETENTION_DAYS`]. Without it, events
    /// are kept for ever.
    pub retention: Option<u32>,
    /// The Lambda function, by its generated name, whose log group this
    /// is: the group's name is `/aws/lambda/` followed by it.
    #[prop(immutable)]
    pub function: Option<String>,
}

/// The tag a Lambda function's deploy puts on the log group it makes for
/// the function, naming the function. A companion is applied after the
/// resource it goes with, and the group's name comes from the function's,
/// so the function's deploy makes the group before any version can run.
/// The group resource then creates it, as its plan said, by taking it
/// over, which adds its instance tag. Until then the function answers for
/// the group: deleting the function deletes it. It goes once the SDK can
/// order a companion before its parent.
#[cfg(not(spelter_function))]
pub(crate) const MADE_FOR: &str = "spelter:made-for-function";

/// The retention periods CloudWatch Logs accepts, in days, from
/// <https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_PutRetentionPolicy.html>.
pub const RETENTION_DAYS: [u32; 22] = [
    1, 3, 5, 7, 14, 30, 60, 90, 120, 150, 180, 365, 400, 545, 731, 1096, 1827, 2192, 2557, 2922,
    3288, 3653,
];
