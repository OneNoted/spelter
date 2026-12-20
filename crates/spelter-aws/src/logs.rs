//! CloudWatch Logs.

#[cfg(not(spelter_function))]
mod deploy;

use crate::aws::Aws;

/// What a log group reports.
#[spelter::attrs]
pub struct GroupAttrs {
    pub name: String,
    /// The group's ARN, without the `:*` that names its streams.
    pub arn: String,
    /// Days its events are kept, or `None` for ever.
    pub retention: Option<u32>,
    /// When CloudWatch Logs made it, in milliseconds since 1970, as
    /// [`DescribeLogGroups`](https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_LogGroup.html)
    /// reports it: what tells this group from one made later under its
    /// name.
    #[serde(default)]
    pub created: Option<i64>,
}

/// A CloudWatch Logs log group. Deleting it deletes its events.
///
/// Every [`lambda::Function`](crate::lambda::Function) declares its own,
/// with the function's ID followed by `Logs`, and sends its logs there. It
/// is deployed before the function, so every version callers can reach has
/// it, and it follows its function: its removal policy, protection and
/// renames are the function's, so a retained function keeps its logs and a
/// function that is destroyed or replaced takes its log history with it.
/// Set its retention with the function's `log_retention`.
///
/// A group is this stack's by evidence, never by its name alone:
///
/// - It carries this instance's tag, with this stack's, stage's and
///   resource's.
/// - It carries no instance tag, was applied as this instance's before,
///   and still carries this stack's, stage's and resource's tags.
/// - It carries no instance tag, was applied as this instance's before,
///   and is the group CloudWatch Logs made then, by its creation time.
///
/// Any other group of the same name is someone else's: one tagged by
/// another instance, and one never applied that carries only tags a
/// person put there. Someone else's group is taken over only when adoption
/// is asked for, and nothing deletes it when its function goes.
#[spelter::resource("AWS.Logs.LogGroup", attrs = GroupAttrs, provider = Aws)]
pub struct Group {
    /// The group's name. Without it, the group is named `/aws/lambda/`
    /// followed by a name made from the stack, stage and ID, which keeps
    /// stages apart and lets a replacement exist beside the original.
    /// Changing it replaces the group.
    #[prop(immutable)]
    pub name: Option<String>,
    /// Days to keep events: one of [`RETENTION_DAYS`]. Without it, events
    /// are kept for ever.
    pub retention: Option<u32>,
}

/// The retention periods CloudWatch Logs accepts, in days, from
/// <https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_PutRetentionPolicy.html>.
pub const RETENTION_DAYS: [u32; 22] = [
    1, 3, 5, 7, 14, 30, 60, 90, 120, 150, 180, 365, 400, 545, 731, 1096, 1827, 2192, 2557, 2922,
    3288, 3653,
];
