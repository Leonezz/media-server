use analyzer_app::{AppCommand, Location, SessionState};

/// Search the active arena, including collapsed branches. A suffix alone
/// cannot distinguish two slices with identically named syntax fields.
pub(crate) fn find_field(tab: &SessionState, query: &str) -> Result<AppCommand, String> {
    let view = tab
        .inspect_view
        .as_ref()
        .ok_or("No syntax for this selection")?;
    let root = view.tree.root().ok_or("Empty syntax tree")?;
    let locate = |id| {
        AppCommand::Locate(Location::Field {
            target: view.target,
            id,
        })
    };
    let input = query.trim();
    if input.eq_ignore_ascii_case(root.name()) {
        return Ok(locate(root.id));
    }
    let pattern = match input.split_once('.') {
        Some((name, rest)) if name.eq_ignore_ascii_case(root.name()) => rest,
        _ => input,
    };
    if pattern.split('.').any(str::is_empty) {
        return Err("Enter a field name or dotted path".into());
    }
    let leaf = pattern.rsplit('.').next().unwrap_or(pattern);
    let name = leaf.split_once('[').map_or(leaf, |(name, _)| name);
    let mut exact = false;
    let mut count = 0;
    let mut choices = Vec::new();
    // Only allocate paths for matching leaves. Keep a bounded set of
    // suggestions, but look for exact matches even at the end of the tree.
    for node in view.tree.nodes.iter().skip(1) {
        if !node.name().eq_ignore_ascii_case(name) {
            continue;
        }
        let path = view.tree.node_path(node.id);
        let logical = view.tree.logical_node_path(node.id);
        let matches = |p: &str| p.eq_ignore_ascii_case(pattern);
        let suffix = |p: &str| {
            p.len()
                .checked_sub(pattern.len())
                .and_then(|at| p.split_at_checked(at))
                .is_some_and(|(prefix, rest)| prefix.ends_with('.') && matches(rest))
        };
        let full = matches(&path) || matches(&logical);
        if full && !exact {
            count = 0;
            choices.clear();
            exact = true;
        } else if !full
            && (exact
                || !(suffix(&path)
                    || suffix(&logical)
                    || node.name().eq_ignore_ascii_case(pattern)))
        {
            continue;
        }
        count += 1;
        if choices.len() < 6 {
            choices.push((node.id, path));
        }
    }
    if count == 0 {
        return Err(
            "Field not found in this layer. Expand a range or locate its byte first.".into(),
        );
    }
    if count == 1 && view.path_unambiguous(pattern) {
        return Ok(locate(choices[0].0));
    }
    let paths = choices
        .into_iter()
        .map(|(_, path)| path)
        .collect::<Vec<_>>()
        .join("  |  ");
    Err(format!("Ambiguous field. Use a full path · {paths}"))
}
