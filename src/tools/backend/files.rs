//! Tool file operations: workspace-confined reads, writes, edits and directory listings.
use super::*;
use crate::tools::{CaseMode, SearchMode, SearchOutput};
use regex::{Regex, RegexBuilder};
use std::collections::VecDeque;
const SEARCH_REGEX_SIZE_LIMIT: usize = 4 * 1024 * 1024;
const SEARCH_REGEX_DFA_SIZE_LIMIT: usize = 2 * 1024 * 1024;

pub(super) enum SearchMatcher {
    Literal(String),
    Regex(Regex),
}

impl SearchMatcher {
    pub(super) fn new(
        query: &str,
        case_mode: CaseMode,
        mode: SearchMode,
    ) -> Result<Self, ToolError> {
        if mode == SearchMode::Literal && case_mode == CaseMode::Sensitive {
            return Ok(Self::Literal(query.to_owned()));
        }
        let pattern = if mode == SearchMode::Literal {
            regex::escape(query)
        } else {
            query.to_owned()
        };
        let regex = RegexBuilder::new(&pattern)
            .case_insensitive(case_mode == CaseMode::Insensitive)
            .size_limit(SEARCH_REGEX_SIZE_LIMIT)
            .dfa_size_limit(SEARCH_REGEX_DFA_SIZE_LIMIT)
            .build()
            .map_err(|error| match error {
                regex::Error::CompiledTooBig(_) => format_err("regex_too_complex"),
                _ => format_err("invalid_regex"),
            })?;
        Ok(Self::Regex(regex))
    }

    fn find(&self, line: &str) -> Option<(usize, usize)> {
        match self {
            Self::Literal(query) => line.find(query).map(|start| (start, query.len())),
            Self::Regex(regex) => regex.find(line).map(|m| (m.start(), m.end() - m.start())),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WalkKind {
    File,
    Directory,
}

#[derive(Clone, Debug)]
struct WalkedEntry {
    relative: PathBuf,
    display: PathBuf,
    kind: WalkKind,
    size: u64,
    stamp: Stamp,
}

#[derive(Clone)]
struct ContextLine {
    line: usize,
    text: String,
    truncated: bool,
}

#[derive(Clone, Copy)]
struct SearchRule<'a> {
    matcher: &'a SearchMatcher,
    context: usize,
}

struct PendingMatch {
    value: Value,
    remaining_after: usize,
}

struct SearchAccumulator {
    offset: usize,
    limit: usize,
    seen_matches: usize,
    page: Vec<PendingMatch>,
    has_more: bool,
    truncated: bool,
    stop: bool,
}

impl SearchAccumulator {
    fn new(offset: usize, limit: usize) -> Self {
        Self {
            offset,
            limit,
            seen_matches: 0,
            page: Vec::new(),
            has_more: false,
            truncated: false,
            stop: false,
        }
    }

    fn flush_after(&mut self, line: usize, text: &str, truncated: bool) {
        for pending in &mut self.page {
            if pending.remaining_after == 0 {
                continue;
            }
            pending.value["after"]
                .as_array_mut()
                .expect("after is an array")
                .push(json!({"line":line,"text":text,"text_truncated":truncated}));
            pending.remaining_after -= 1;
        }
    }

    fn process_line(
        &mut self,
        line_number: usize,
        line: &str,
        line_start: usize,
        rule: SearchRule,
        before: &VecDeque<ContextLine>,
        path: &Path,
    ) {
        let (line_text, line_truncated) = clipped(line, MAX_SEARCH_LINE_BYTES);
        self.flush_after(line_number, &line_text, line_truncated);
        if let Some((position, length)) = rule.matcher.find(line) {
            self.seen_matches += 1;
            if self.seen_matches > self.offset
                && self.seen_matches <= self.offset.saturating_add(self.limit)
            {
                let before_values: Vec<Value> = before
                    .iter()
                    .map(|context| {
                        json!({"line":context.line,"text":context.text,
                            "text_truncated":context.truncated})
                    })
                    .collect();
                let value = json!({
                    "path": path.to_string_lossy(),
                    "line": line_number,
                    "byte_offset": line_start + position,
                    "byte_length": length,
                    "text": line_text,
                    "text_truncated": line_truncated,
                    "before": before_values,
                    "after": [],
                });
                self.page.push(PendingMatch {
                    value,
                    remaining_after: rule.context,
                });
            } else if self.seen_matches > self.offset.saturating_add(self.limit) {
                // One extra match proves there is a next page; no content is
                // retained for it beyond the page already selected.
                self.has_more = true;
                self.stop = true;
            }
        }
        if self.seen_matches >= MAX_SEARCH_MATCHES {
            self.truncated = true;
            self.stop = true;
        }
    }

    fn page_complete(&self) -> bool {
        self.stop && self.page.iter().all(|pending| pending.remaining_after == 0)
    }

    fn finish_file(&mut self) {
        for pending in &mut self.page {
            pending.remaining_after = 0;
        }
    }
}

fn count_search_matches(
    text: &str,
    matcher: &SearchMatcher,
    limit: usize,
    cancel: &CancellationToken,
    not_after: Option<std::time::Instant>,
) -> Result<(usize, bool), ToolError> {
    let mut count = 0usize;
    let mut line_start = 0usize;
    let mut checked = 0usize;
    while line_start < text.len() {
        if checked.is_multiple_of(256) {
            check_start(cancel, not_after)?;
        }
        checked += 1;
        let line_end = text[line_start..]
            .find('\n')
            .map(|relative| line_start + relative)
            .unwrap_or(text.len());
        let raw = &text[line_start..line_end];
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if matcher.find(line).is_some() {
            count += 1;
            if count >= limit {
                return Ok((count, true));
            }
        }
        line_start = line_end.saturating_add(1);
    }
    Ok((count, false))
}

fn search_text(
    text: &str,
    display: &Path,
    matcher: &SearchMatcher,
    context: usize,
    accumulator: &mut SearchAccumulator,
    cancel: &CancellationToken,
    not_after: Option<std::time::Instant>,
) -> Result<(), ToolError> {
    let mut before: VecDeque<ContextLine> = VecDeque::new();
    let mut line_number = 1usize;
    let mut line_start = 0usize;
    let mut checked = 0usize;
    while line_start < text.len() {
        if checked.is_multiple_of(256) {
            check_start(cancel, not_after)?;
        }
        checked += 1;
        let line_end = text[line_start..]
            .find('\n')
            .map(|relative| line_start + relative)
            .unwrap_or(text.len());
        let raw = &text[line_start..line_end];
        let visible_end = if raw.ends_with('\r') {
            raw.len() - 1
        } else {
            raw.len()
        };
        let line = &raw[..visible_end];
        accumulator.process_line(
            line_number,
            line,
            line_start,
            SearchRule { matcher, context },
            &before,
            display,
        );
        if accumulator.page_complete() {
            return Ok(());
        }
        if context > 0 {
            let (context_text, context_truncated) = clipped(line, MAX_SEARCH_LINE_BYTES);
            before.push_back(ContextLine {
                line: line_number,
                text: context_text,
                truncated: context_truncated,
            });
            while before.len() > context {
                before.pop_front();
            }
        }
        if line_end == text.len() {
            break;
        }
        line_start = line_end + 1;
        line_number += 1;
    }
    Ok(())
}

fn combined_path(base: &Path, relative: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in base.components().chain(relative.components()) {
        if let std::path::Component::Normal(part) = component {
            result.push(part);
        }
    }
    if result.as_os_str().is_empty() {
        result.push(".");
    }
    result
}

fn skip_walk_name(name: &str) -> bool {
    name.starts_with('.') || name.len() > 255 || secret_component(name)
}

pub(super) struct SearchControl<'a> {
    pub(super) cancel: &'a CancellationToken,
    pub(super) start: StartFn,
    pub(super) not_after: Option<std::time::Instant>,
}

impl Inner {
    #[cfg(test)]
    fn take_search_snapshot_hook(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        self.search_snapshot_hook
            .lock()
            .expect("search snapshot hook lock")
            .take()
    }

    #[cfg(test)]
    fn fire_search_interleave_hook(&self) {
        let hook = self
            .search_interleave_hook
            .lock()
            .expect("search interleave hook lock")
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    fn begin_directory_scan(
        &self,
        target: &DirectoryTarget,
        cancel: &CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
    ) -> Result<ProtectionSnapshot, ToolError> {
        check_start(cancel, not_after)?;
        self.verify_directory(target)?;
        check_start(cancel, not_after)?;
        start()?;
        // No entries iterator, entry metadata or file content before admission.
        check_start(cancel, not_after)?;
        let protection = self.snapshot_live_protection()?;
        check_start(cancel, not_after)?;
        self.verify_directory(target)?;
        if protection.contains(&self.root_path.join(&target.resolved)) {
            return Err(err("harness_path_protected"));
        }
        Ok(protection)
    }

    fn walk_entries(
        &self,
        target: &DirectoryTarget,
        protection: &ProtectionSnapshot,
        cancel: &CancellationToken,
        not_after: Option<std::time::Instant>,
    ) -> Result<(Vec<WalkedEntry>, bool), ToolError> {
        self.walk_entries_with_excludes(target, protection, &[], cancel, not_after)
    }

    fn walk_entries_with_excludes(
        &self,
        target: &DirectoryTarget,
        protection: &ProtectionSnapshot,
        exclude_globs: &[GlobPattern],
        cancel: &CancellationToken,
        not_after: Option<std::time::Instant>,
    ) -> Result<(Vec<WalkedEntry>, bool), ToolError> {
        let root = target.dir.try_clone().map_err(io_error)?;
        let mut stack = vec![(PathBuf::new(), root, 0usize)];
        let mut entries = Vec::new();
        let mut scanned = 0usize;
        let mut truncated = false;
        #[cfg(test)]
        self.record_list_read();
        'walk: while let Some((directory_relative, directory, depth)) = stack.pop() {
            check_start(cancel, not_after)?;
            let directory_display = combined_path(&target.resolved, &directory_relative);
            self.check_handle_location(directory.as_raw_fd(), &directory_display)?;
            let before = stamp(&directory.dir_metadata().map_err(io_error)?);
            let mut names = Vec::new();
            for entry in directory.entries().map_err(io_error)? {
                check_start(cancel, not_after)?;
                if scanned >= MAX_SEARCH_ENTRIES {
                    truncated = true;
                    break;
                }
                scanned += 1;
                let entry = entry.map_err(io_error)?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if skip_walk_name(name) {
                    continue;
                }
                names.push(name.to_owned());
            }
            names.sort();
            for name in names {
                check_start(cancel, not_after)?;
                let relative = directory_relative.join(&name);
                let display = combined_path(&target.resolved, &relative);
                if display.as_os_str().len() > MAX_PATH {
                    truncated = true;
                    continue;
                }
                let absolute = self.root_path.join(&display);
                if protection.contains(&absolute) || self.is_excluded_external_path(&absolute) {
                    continue;
                }
                let metadata = match directory.symlink_metadata(&name) {
                    Ok(metadata) => metadata,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => return Err(io_error(error)),
                };
                if metadata.is_dir() {
                    if exclude_globs
                        .iter()
                        .any(|pattern| pattern.prunes_dir(&relative))
                    {
                        continue;
                    }
                    if depth >= MAX_SEARCH_DEPTH {
                        truncated = true;
                        continue;
                    }
                    let child = match directory.open_dir(&name) {
                        Ok(child) => child,
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                            ) =>
                        {
                            continue;
                        }
                        Err(error) => return Err(io_error(error)),
                    };
                    self.check_handle_location(child.as_raw_fd(), &display)?;
                    let child_metadata = child.dir_metadata().map_err(io_error)?;
                    if identity(&child_metadata) != identity(&metadata) {
                        return Err(err("conflict"));
                    }
                    entries.push(WalkedEntry {
                        relative: relative.clone(),
                        display,
                        kind: WalkKind::Directory,
                        size: metadata.len(),
                        stamp: stamp(&metadata),
                    });
                    stack.push((relative, child, depth + 1));
                } else if metadata.is_file() && metadata.nlink() == 1 {
                    entries.push(WalkedEntry {
                        relative,
                        display,
                        kind: WalkKind::File,
                        size: metadata.len(),
                        stamp: stamp(&metadata),
                    });
                }
                // Symlinks, hard links and special files are omitted.
            }
            self.check_handle_location(directory.as_raw_fd(), &directory_display)?;
            if before != stamp(&directory.dir_metadata().map_err(io_error)?) {
                return Err(err("conflict"));
            }
            if truncated {
                break 'walk;
            }
        }
        self.verify_directory(target)?;
        Ok((entries, truncated))
    }

    pub(super) fn list_directory(
        &self,
        args: ListArgs,
        target: DirectoryTarget,
        cancel: &CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
    ) -> ToolOutcome {
        let result = (|| {
            let protection = self.begin_directory_scan(&target, cancel, start, not_after)?;
            let before = stamp(&target.dir.dir_metadata().map_err(io_error)?);
            let mut entries = Vec::new();
            #[cfg(test)]
            self.record_list_read();
            for (index, entry) in target.dir.entries().map_err(io_error)?.enumerate() {
                check_start(cancel, not_after)?;
                if index >= MAX_LIST_SCAN {
                    return Err(err("directory_too_large"));
                }
                let entry = entry.map_err(io_error)?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if name.starts_with('.') || name.len() > 255 || secret_component(name) {
                    continue;
                }
                let relative = target.resolved.join(name);
                let absolute = self.root_path.join(&relative);
                if protection.contains(&absolute) || self.is_excluded_external_path(&absolute) {
                    continue;
                }
                // Never follow an entry symlink; omit links, hard links and devices.
                let m = target.dir.symlink_metadata(name).map_err(io_error)?;
                let kind = if m.is_dir() {
                    "directory"
                } else if m.is_file() && m.nlink() == 1 {
                    "file"
                } else {
                    continue;
                };
                entries.push((name.to_owned(), kind, m.len()));
            }
            self.verify_directory(&target)?;
            if before != stamp(&target.dir.dir_metadata().map_err(io_error)?) {
                return Err(err("conflict"));
            }
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let offset = args.offset.unwrap_or(0);
            let limit = args.limit.unwrap_or(100);
            let mut page: Vec<Value> = entries
                .iter()
                .skip(offset)
                .take(limit)
                .map(|(name, kind, size)| json!({"name":name,"type":kind,"size":size}))
                .collect();
            loop {
                let end = offset.saturating_add(page.len());
                let more = end < entries.len();
                let value = json!({"path":target.resolved,"offset":offset,"entries":page,
                        "next_offset":if more { Some(end) } else { None },"has_more":more,
                        "ordering":"name","hidden_entries":"omitted","snapshot":false});
                if serde_json::to_vec(&value).expect("JSON").len() <= self.settings.max_output_bytes
                {
                    return Ok(ToolOutcome {
                        status: "completed".into(),
                        effect: "none".into(),
                        result: value,
                        artifacts: vec![],
                    });
                }
                if page.pop().is_none() || page.is_empty() {
                    return Err(err("output_limit"));
                }
            }
        })();
        match result {
            Ok(v) => v,
            Err(e) => before_start_failure(e),
        }
    }

    fn read_search_text(
        &self,
        entry: &WalkedEntry,
        cancel: &CancellationToken,
        not_after: Option<std::time::Instant>,
    ) -> Result<Option<String>, ToolError> {
        check_start(cancel, not_after)?;
        let display = entry.display.as_path();
        let parent = display
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let name = match display.file_name() {
            Some(name) => name.to_os_string(),
            None => return Err(err("conflict")),
        };
        let directory = match self.root.open_dir(parent) {
            Ok(directory) => directory,
            Err(_) => return Err(err("conflict")),
        };
        self.check_handle_location(directory.as_raw_fd(), parent)?;
        let metadata = match directory.symlink_metadata(&name) {
            Ok(metadata) => metadata,
            Err(_) => return Err(err("conflict")),
        };
        // The entry was enumerated by the walker. If its reopened metadata
        // differs in any identity/type/size/link/time field, the snapshot no
        // longer describes the file the walker selected. Never downgrade this
        // to a contentless skip: it is an execution conflict.
        if stamp(&metadata) != entry.stamp {
            return Err(err("conflict"));
        }
        check_regular(&metadata, self.settings.max_file_bytes)?;
        let target = Target {
            requested: display.to_path_buf(),
            resolved: display.to_path_buf(),
            parent: parent.to_path_buf(),
            name: name.clone(),
            parent_id: identity(&directory.dir_metadata().map_err(io_error)?),
            entry: Some(entry.stamp.clone()),
        };
        #[cfg(test)]
        self.fire_search_interleave_hook();
        check_start(cancel, not_after)?;
        let mut file = open_existing(self, &directory, &target, self.settings.max_file_bytes)
            .map_err(|_| err("conflict"))?;
        check_start(cancel, not_after)?;
        #[cfg(test)]
        self.record_content_read();
        #[cfg(test)]
        let after_chunk = self.take_search_snapshot_hook();
        let (bytes, _) = snapshot_with_deadline(
            &mut file,
            self.settings.max_file_bytes,
            cancel,
            not_after,
            #[cfg(test)]
            after_chunk,
        )
        .map_err(|error| {
            if matches!(error.code, "cancelled" | "timeout") {
                error
            } else {
                err("conflict")
            }
        })?;
        self.check_handle_location(file.as_raw_fd(), display)?;
        let text = match std::str::from_utf8(&bytes) {
            Ok(text) => text,
            Err(_) => return Ok(None),
        };
        if text.contains('\0') {
            return Ok(None);
        }
        Ok(Some(text.to_owned()))
    }

    pub(super) fn search_files(
        &self,
        args: SearchArgs,
        matcher: SearchMatcher,
        glob: Option<GlobPattern>,
        exclude_globs: Vec<GlobPattern>,
        target: SearchTarget,
        control: SearchControl<'_>,
    ) -> ToolOutcome {
        let SearchControl {
            cancel,
            start,
            not_after,
        } = control;
        let result = (|| {
            let (root, walked, mut truncated) = match target {
                SearchTarget::Directory(dir) => {
                    let protection = self.begin_directory_scan(&dir, cancel, start, not_after)?;
                    let (entries, truncated) = self.walk_entries_with_excludes(
                        &dir,
                        &protection,
                        &exclude_globs,
                        cancel,
                        not_after,
                    )?;
                    (dir.resolved, entries, truncated)
                }
                SearchTarget::File(file) => {
                    check_start(cancel, not_after)?;
                    self.verify(&file, false)?;
                    start()?;
                    check_start(cancel, not_after)?;
                    self.verify(&file, false)?;
                    let stamp = file.entry.ok_or_else(|| err("conflict"))?;
                    let entry = WalkedEntry {
                        relative: PathBuf::from(
                            file.resolved
                                .file_name()
                                .ok_or_else(|| err("invalid_path"))?,
                        ),
                        display: file.resolved.clone(),

                        kind: WalkKind::File,
                        size: stamp.size,
                        stamp,
                    };
                    (file.resolved, vec![entry], false)
                }
            };
            let mut files = Vec::new();
            for entry in walked {
                if entry.kind != WalkKind::File {
                    continue;
                }
                if let Some(pattern) = &glob
                    && !pattern.matches(&entry.relative)
                {
                    continue;
                }
                if exclude_globs
                    .iter()
                    .any(|pattern| pattern.matches(&entry.relative))
                {
                    continue;
                }
                if files.len() >= MAX_SEARCH_FILES {
                    truncated = true;
                    break;
                }
                if entry.size > self.settings.max_file_bytes as u64 {
                    continue;
                }
                files.push(entry);
            }
            files.sort_by(|a, b| a.relative.cmp(&b.relative));
            let offset = args.offset.unwrap_or(0);
            let limit = args.limit.unwrap_or(SEARCH_DEFAULT_LIMIT);
            let context = args.context_lines.unwrap_or(SEARCH_DEFAULT_CONTEXT);
            let output = args.output.unwrap_or(SearchOutput::Matches);
            if output != SearchOutput::Matches {
                let mut matched = Vec::new();
                let mut total_matches = 0usize;
                let mut total_bytes = 0usize;
                for entry in files {
                    check_start(cancel, not_after)?;
                    let size = entry.size as usize;
                    if total_bytes.saturating_add(size) > MAX_SEARCH_BYTES {
                        truncated = true;
                        break;
                    }
                    total_bytes = total_bytes.saturating_add(size);
                    let text = match self.read_search_text(&entry, cancel, not_after) {
                        Ok(Some(text)) => text,
                        Ok(None) => continue,
                        Err(error) => return Err(error),
                    };
                    if output == SearchOutput::Files {
                        let (count, _) =
                            count_search_matches(&text, &matcher, 1, cancel, not_after)?;
                        if count > 0 {
                            matched.push((entry.display.to_string_lossy().into_owned(), 1));
                        }
                        continue;
                    }
                    let remaining = MAX_SEARCH_MATCHES.saturating_sub(total_matches);
                    if remaining == 0 {
                        truncated = true;
                        break;
                    }
                    let (count, capped) =
                        count_search_matches(&text, &matcher, remaining, cancel, not_after)?;
                    if count == 0 {
                        continue;
                    }
                    total_matches += count;
                    matched.push((entry.display.to_string_lossy().into_owned(), count));
                    if capped {
                        truncated = true;
                        break;
                    }
                }
                let start = offset.min(matched.len());
                let end = start.saturating_add(limit).min(matched.len());
                let mut page: Vec<Value> = matched[start..end]
                    .iter()
                    .map(|(path, count)| {
                        if output == SearchOutput::Files {
                            json!(path)
                        } else {
                            json!({"path": path, "count": count})
                        }
                    })
                    .collect();
                let mut has_more = end < matched.len();
                loop {
                    let mut value = json!({
                        "path": root.to_string_lossy(),
                        "query": args.query,
                        "glob": args.glob,
                        "output": if output == SearchOutput::Files {"files"} else {"count"},
                        "offset": offset,
                        "limit": limit,
                        "files": page,
                        "next_offset": if has_more {Some(offset.saturating_add(page.len()))} else {None},
                        "has_more": has_more,
                        "truncated": truncated,
                        "ordering": "path",
                        "snapshot": false,
                    });
                    if output == SearchOutput::Count {
                        value["total_matches"] = json!(total_matches);
                    }
                    if serde_json::to_vec(&value).expect("JSON").len()
                        <= self.settings.max_output_bytes
                    {
                        return Ok(ToolOutcome {
                            status: "completed".into(),
                            result: value,
                            effect: "none".into(),
                            artifacts: vec![],
                        });
                    }
                    if page.pop().is_none() {
                        return Err(err("output_limit"));
                    }
                    truncated = true;
                    has_more = true;
                    if page.is_empty() {
                        return Err(err("output_limit"));
                    }
                }
            }
            let mut accumulator = SearchAccumulator::new(offset, limit);
            let mut total_bytes = 0usize;
            for entry in files {
                if accumulator.stop {
                    break;
                }
                check_start(cancel, not_after)?;
                let size = entry.size as usize;
                if total_bytes.saturating_add(size) > MAX_SEARCH_BYTES {
                    truncated = true;
                    break;
                }
                total_bytes = total_bytes.saturating_add(size);
                let text = match self.read_search_text(&entry, cancel, not_after) {
                    Ok(Some(text)) => text,
                    Ok(None) => continue,
                    Err(error) => return Err(error),
                };
                search_text(
                    &text,
                    &entry.display,
                    &matcher,
                    context,
                    &mut accumulator,
                    cancel,
                    not_after,
                )?;
                accumulator.finish_file();
                if accumulator.stop {
                    break;
                }
            }
            truncated |= accumulator.truncated;
            let mut has_more = accumulator.has_more;
            let mut page: Vec<Value> = accumulator
                .page
                .into_iter()
                .map(|pending| pending.value)
                .collect();
            loop {
                let end = offset.saturating_add(page.len());
                let value = json!({
                    "path":root.to_string_lossy(),
                    "query":args.query,
                    "glob":args.glob,
                    "context_lines":context,
                    "offset":offset,
                    "limit":limit,
                    "matches":page,
                    "next_offset":if has_more {Some(end)} else {None},
                    "has_more":has_more,
                    "truncated":truncated,
                    "ordering":"path,line",
                    "snapshot":false,
                });
                if serde_json::to_vec(&value).expect("JSON").len() <= self.settings.max_output_bytes
                {
                    return Ok(ToolOutcome {
                        status: "completed".into(),
                        result: value,
                        effect: "none".into(),
                        artifacts: vec![],
                    });
                }
                if page.pop().is_none() {
                    return Err(err("output_limit"));
                }
                truncated = true;
                has_more = true;
                if page.is_empty() {
                    return Err(err("output_limit"));
                }
            }
        })();
        match result {
            Ok(v) => v,
            Err(e) => before_start_failure(e),
        }
    }

    pub(super) fn glob_files(
        &self,
        args: GlobArgs,
        pattern: GlobPattern,
        target: DirectoryTarget,
        cancel: &CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
    ) -> ToolOutcome {
        let result = (|| {
            let protection = self.begin_directory_scan(&target, cancel, start, not_after)?;
            let (walked, mut truncated) =
                self.walk_entries(&target, &protection, cancel, not_after)?;
            let kind = args.kind.unwrap_or(GlobKind::File);
            let mut hits = Vec::new();
            for entry in walked {
                if kind == GlobKind::File && entry.kind != WalkKind::File {
                    continue;
                }
                if kind == GlobKind::Directory && entry.kind != WalkKind::Directory {
                    continue;
                }
                if !pattern.matches(&entry.relative) {
                    continue;
                }
                if hits.len() >= MAX_GLOB_MATCHES {
                    truncated = true;
                    break;
                }
                hits.push(entry);
            }
            hits.sort_by(|a, b| a.relative.cmp(&b.relative));
            let offset = args.offset.unwrap_or(0);
            let limit = args.limit.unwrap_or(GLOB_DEFAULT_LIMIT);
            let mut page: Vec<Value> = hits
                .iter()
                .skip(offset)
                .take(limit)
                .map(|entry| {
                    json!({"path":entry.display.to_string_lossy(),
                    "kind":match entry.kind {
                        WalkKind::File => "file",
                        WalkKind::Directory => "directory",
                    }})
                })
                .collect();
            loop {
                let end = offset.saturating_add(page.len());
                let has_more = end < hits.len();
                let value = json!({
                    "path":target.resolved.to_string_lossy(),
                    "pattern":args.pattern,
                    "kind":match kind {
                        GlobKind::File => "file",
                        GlobKind::Directory => "directory",
                    },
                    "offset":offset,
                    "limit":limit,
                    "entries":page,
                    "next_offset":if has_more {Some(end)} else {None},
                    "has_more":has_more,
                    "truncated":truncated,
                    "ordering":"path",
                    "snapshot":false,
                });
                if serde_json::to_vec(&value).expect("JSON").len() <= self.settings.max_output_bytes
                {
                    return Ok(ToolOutcome {
                        status: "completed".into(),
                        result: value,
                        effect: "none".into(),
                        artifacts: vec![],
                    });
                }
                if page.pop().is_none() {
                    return Err(err("output_limit"));
                }
                truncated = true;
                if page.is_empty() {
                    return Err(err("output_limit"));
                }
            }
        })();
        match result {
            Ok(v) => v,
            Err(e) => before_start_failure(e),
        }
    }

    pub(super) fn read_file(
        &self,
        args: ReadArgs,
        target: Target,
        cancel: &CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
    ) -> ToolOutcome {
        let result = (|| {
            let dir = self.verify(&target, false)?;
            let mut file = open_existing(self, &dir, &target, self.settings.max_file_bytes)?;
            check_start(cancel, not_after)?;
            start()?;
            // Revalidate after admission callbacks before reading user content.
            self.verify(&target, false)?;
            self.check_handle_location(file.as_raw_fd(), &target.resolved)?;
            // After admission, preserve factual cancellation/publication semantics.
            #[cfg(test)]
            self.record_content_read();
            let (bytes, _) = snapshot(&mut file, self.settings.max_file_bytes, cancel)?;
            self.check_handle_location(file.as_raw_fd(), &target.resolved)?;
            self.verify(&target, false)?;
            let text = std::str::from_utf8(&bytes).map_err(|_| err("not_utf8"))?;
            let mut result = json!({"sha256":hash(&bytes),"size":bytes.len(),"encoding":"utf-8"});
            if args.metadata_only {
                result["line_count"] = json!(text.lines().count());
                return Ok(ToolOutcome {
                    status: "completed".into(),
                    result,
                    effect: "none".into(),
                    artifacts: Vec::new(),
                });
            }
            let (offset, end) = if args.line_mode() {
                let first = args.start_line.unwrap_or(1);
                let last = args.end_line.unwrap_or(usize::MAX);
                let mut offset = 0;
                let mut end = 0;
                let mut line_count = 0;
                for (index, line) in text.split_inclusive('\n').enumerate() {
                    let number = index + 1;
                    line_count = number;
                    if number < first {
                        offset += line.len();
                    }
                    if number <= last {
                        end += line.len();
                    }
                }
                if first > line_count && !(line_count == 0 && first == 1) {
                    return Err(format_err("invalid_range"));
                }
                result["line_count"] = json!(line_count);
                result["start_line"] = json!(first);
                result["end_line"] = json!(last.min(line_count));
                (offset, end)
            } else {
                let offset = args.offset.unwrap_or(0);
                if offset > bytes.len() || !text.is_char_boundary(offset) {
                    return Err(format_err("invalid_range"));
                }
                let mut end = offset
                    .saturating_add(args.limit.unwrap_or(self.settings.max_file_bytes))
                    .min(bytes.len());
                // A byte limit is an upper bound: do not cut a UTF-8 character.
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                (offset, end)
            };
            let selected = &text[offset..end];
            let preview = preview_text(selected, self.settings.preview_bytes);
            let mut artifacts = Vec::new();
            result["offset"] = json!(offset);
            result["end"] = json!(end);
            result["selected_bytes"] = json!(end - offset);
            result["preview"] = json!(preview);
            result["preview_truncated"] = json!(preview.len() != selected.len());
            if preview.len() != selected.len() {
                // `end` describes the selection, not the visible prefix. Resume
                // after that prefix; never advertise a cursor that cannot advance.
                if !preview.is_empty() {
                    result["next_offset"] = json!(offset + preview.len());
                }
                let asset = artifact(selected.as_bytes().to_vec(), "text/plain; charset=utf-8");
                result["artifact"] = json!({"sha256":asset.sha256,"bytes":asset.bytes.len(),"media_type":asset.media_type});
                artifacts.push(asset);
            }
            Ok(ToolOutcome {
                status: "completed".into(),
                result,
                effect: "none".into(),
                artifacts,
            })
        })();
        match result {
            Ok(v) => v,
            Err(e) if e.code == "cancelled" => cancelled("none"),
            Err(e) => failure(e, "none"),
        }
    }

    pub(super) fn write_file(
        &self,
        mut args: WriteArgs,
        edits: Option<Vec<Edit>>,
        target: Target,
        cancel: &CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
    ) -> ToolOutcome {
        let mut publication_may_have_effect = false;
        let mut locations = Vec::new();
        let mut edit_preview = String::new();
        let mut failed_edit_number = None;
        let result = (|| {
            let dir = self.verify(&target, args.create_new)?;
            let existing = if args.create_new {
                None
            } else {
                Some(open_existing(
                    self,
                    &dir,
                    &target,
                    self.settings.max_file_bytes,
                )?)
            };
            check_start(cancel, not_after)?;
            start()?;
            // Admission may have waited or changed the target; never read a moved alias.
            self.verify(&target, args.create_new)?;
            // After admission, preserve factual cancellation/publication semantics.
            if let Some(mut file) = existing {
                self.check_handle_location(file.as_raw_fd(), &target.resolved)?;
                #[cfg(test)]
                self.record_content_read();
                let (old, _) = snapshot(&mut file, self.settings.max_file_bytes, cancel)?;
                if args.expected_sha256.as_deref() != Some(hash(&old).as_str()) {
                    return Err(err("conflict"));
                }
                if let Some(edits) = &edits {
                    let mut text = String::from_utf8(old).map_err(|_| err("not_utf8"))?;
                    for (ordinal, edit) in edits.iter().enumerate() {
                        check_start(cancel, not_after)?;
                        let offset =
                            crate::tools::local_edit_offset(&text, &edit.old).map_err(|code| {
                                failed_edit_number = Some(ordinal + 1);
                                err(code)
                            })?;
                        let size = text.len() - edit.old.len();
                        if size
                            .checked_add(edit.new.len())
                            .is_none_or(|n| n > self.settings.max_file_bytes)
                        {
                            return Err(err("file_too_large"));
                        }
                        let line = text[..offset].bytes().filter(|b| *b == b'\n').count() + 1;
                        locations.push(json!({"ordinal":ordinal,"offset":offset,"line":line,
                                "removed_bytes":edit.old.len(),"inserted_bytes":edit.new.len(),
                                "coordinate_space":"sequential_intermediate_text"}));
                        let remaining = self
                            .settings
                            .preview_bytes
                            .saturating_sub(edit_preview.len());
                        edit_preview.push_str(preview_text(&edit.new, remaining));
                        text.replace_range(offset..offset + edit.old.len(), &edit.new);
                    }
                    args.content = text;
                }
            }
            // The text path has already checked its admission deadline.
            let mut published = self
                .publish_bytes(
                    &target,
                    args.create_new,
                    args.expected_sha256.as_deref(),
                    args.content.as_bytes(),
                    cancel,
                    None,
                )
                .map_err(|(error, may_have_effect)| {
                    publication_may_have_effect = may_have_effect;
                    error
                })?;
            let preview_truncated = edits.as_ref().is_some_and(|edits| {
                edits.iter().map(|edit| edit.new.len()).sum::<usize>() > edit_preview.len()
            });
            published["changes"] = json!(locations);
            published["change_count"] = json!(edits.as_ref().map_or(0, Vec::len));
            published["preview"] = json!(edit_preview);
            published["preview_kind"] = json!("replacement_text_only");
            published["preview_truncated"] = json!(preview_truncated);
            Ok(ToolOutcome {
                status: "completed".into(),
                effect: "confirmed".into(),
                artifacts: vec![],
                result: published,
            })
        })();
        match result {
            Ok(v) => v,
            Err(e) if publication_may_have_effect => failure(e, "unknown"),
            Err(e) if e.code == "cancelled" => cancelled("none"),
            Err(e) => {
                let conflict = e.code == "conflict";
                let mut outcome = failure(e, "none");
                if let Some(number) = failed_edit_number {
                    outcome.result["edit_number"] = json!(number);
                    outcome.result["published"] = json!(false);
                    outcome.result["hint"] = json!(crate::tools::EDIT_MATCH_HINT);
                } else if conflict {
                    outcome.result["hint"] = json!(crate::tools::FILE_CONFLICT_HINT);
                }
                outcome
            }
        }
    }

    /// Publish bytes for an admitted caller holding the target's writer lock.
    /// The failure flag is true when filesystem effects may have occurred.
    pub(super) fn publish_bytes(
        &self,
        target: &Target,
        create_new: bool,
        expected_sha256: Option<&str>,
        bytes: &[u8],
        cancel: &CancellationToken,
        not_after: Option<std::time::Instant>,
    ) -> Result<Value, (ToolError, bool)> {
        let mut staged = false;
        let result = (|| {
            check_start(cancel, not_after)?;
            if bytes.len() > self.settings.max_file_bytes {
                return Err(err("file_too_large"));
            }
            let dir = self.verify(target, create_new)?;
            let name = OsString::from(format!(".progressive-agent-tmp-{}", Uuid::new_v4()));
            let mut opts = OpenOptions::new();
            opts.write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(nix::libc::O_NOFOLLOW);
            let file = dir.open_with(&name, &opts).map_err(io_error)?;
            staged = true;
            let temp_id = identity(&file.metadata().map_err(io_error)?);
            let mut temp = PrivateTemp {
                dir: &dir,
                name,
                id: temp_id,
                file,
                active: true,
            };
            let abort_before_publish =
                |temp: &mut PrivateTemp<'_>, staged: &mut bool, error: ToolError| -> ToolError {
                    if let Err(cleanup_error) = temp.cleanup().and_then(|()| sync_dir(&dir)) {
                        return cleanup_error;
                    }
                    *staged = false;
                    error
                };
            temp.file
                .write_all(bytes)
                .map_err(|e| abort_before_publish(&mut temp, &mut staged, io_error(e)))?;
            if let Some(old) = &target.entry {
                // Do not widen access by dropping an existing ACL. The new
                // inode stays owner-only; retain only owner rwx bits.
                temp.file
                    .set_permissions(Permissions::from_mode(old.mode & 0o700))
                    .map_err(|e| abort_before_publish(&mut temp, &mut staged, io_error(e)))?;
            }
            temp.file
                .sync_all()
                .map_err(|e| abort_before_publish(&mut temp, &mut staged, io_error(e)))?;
            #[cfg(test)]
            tests::after_stage();
            if let Err(error) = check_start(cancel, not_after) {
                return Err(abort_before_publish(&mut temp, &mut staged, error));
            }
            // Re-read both version and identity immediately before publish.
            // This is intentionally not advertised as CAS against outsiders.
            if let Err(error) = self.verify(target, create_new) {
                return Err(abort_before_publish(&mut temp, &mut staged, error));
            }
            if !create_new {
                let mut current =
                    open_existing(self, &dir, target, self.settings.max_file_bytes)
                        .map_err(|error| abort_before_publish(&mut temp, &mut staged, error))?;
                #[cfg(test)]
                self.record_content_read();
                let (old, _) = snapshot(&mut current, self.settings.max_file_bytes, cancel)
                    .map_err(|error| abort_before_publish(&mut temp, &mut staged, error))?;
                if expected_sha256 != Some(hash(&old).as_str()) {
                    return Err(abort_before_publish(
                        &mut temp,
                        &mut staged,
                        err("conflict"),
                    ));
                }
            }
            if let Err(error) = self.still_parent(target) {
                return Err(abort_before_publish(&mut temp, &mut staged, error));
            }
            if let Err(error) = check_start(cancel, not_after) {
                return Err(abort_before_publish(&mut temp, &mut staged, error));
            }
            if create_new {
                // linkat-style no-clobber publication, unlike exists+rename.
                if let Err(e) = dir.hard_link(&temp.name, &dir, &target.name) {
                    if e.kind() == io::ErrorKind::AlreadyExists {
                        return Err(abort_before_publish(
                            &mut temp,
                            &mut staged,
                            err("conflict"),
                        ));
                    }
                    return Err(io_error(e));
                }
                temp.cleanup()?;
            } else {
                dir.rename(&temp.name, &dir, &target.name)
                    .map_err(io_error)?;
                temp.active = false;
            }
            sync_dir(&dir)?;
            self.still_parent(target)?;
            let published = dir.symlink_metadata(&target.name).map_err(io_error)?;
            if identity(&published) != temp_id || published.len() != bytes.len() as u64 {
                return Err(err("publication_unverified"));
            }
            let published_target = self.resolve(target.requested.clone(), false)?;
            if published_target.resolved != target.resolved
                || published_target.parent_id != target.parent_id
                || published_target.entry.as_ref().map(|s| s.id) != Some(temp_id)
            {
                return Err(err("publication_unverified"));
            }
            // The synced staging inode is the published file. Its contents came from `bytes`.
            Ok(json!({
                "sha256": hash(bytes),
                "size": bytes.len(),
                "created": create_new,
                "condition_scope": "coordinated_harness_writers",
                "permission_policy": "owner_only",
                "durability": "file_and_parent_synced",
            }))
        })();
        result.map_err(|error| (error, staged))
    }
}

#[cfg(test)]
mod tests {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/unit/tools/binary_publication.rs"
    ));
}
