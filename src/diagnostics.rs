use crate::{VersionSelection, resolve, semver::Version};

pub struct UpdateAdvice {
    pub summary: String,
    pub install: Option<Version>,
}

/// The inventory is not a routing constraint. Determine actionable updates with
/// the same matching rules as install but never suggest crossing a major line.
pub fn update_advice(
    selection: &VersionSelection,
    current: &Version,
    releases: &[resolve::ReleaseEntry],
    installed: &[Version],
) -> Option<UpdateAdvice> {
    let request = resolve::parse_request(&selection.spec).ok()?;
    let compatible =
        resolve::find_matching_remote_on_major(&request, releases, Some(current.major));
    let mut notes = Vec::new();
    let mut install = None;
    if let Some(target) = compatible.as_ref().filter(|v| *v > current) {
        if installed.contains(target) {
            notes.push(format!("compatible v{target} already installed"));
        } else {
            notes.push(format!("compatible update: v{target}"));
            install = Some(target.clone());
        }
    }
    if let Some(inventory) = resolve::latest_same_major_release(releases, current.major)
        && inventory > *current
        && compatible.as_ref().is_none_or(|v| inventory > *v)
    {
        let status = if installed.contains(&inventory) {
            "installed"
        } else {
            "available"
        };
        notes.push(format!("v{inventory} {status} but outside this request"));
        if resolve::parse_exact_version_spec(&selection.spec).is_some() {
            notes.push("exact pin; change the configuration explicitly to move off it".into());
        }
    }
    (!notes.is_empty()).then(|| UpdateAdvice {
        summary: notes.join("; "),
        install,
    })
}
