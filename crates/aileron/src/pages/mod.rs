use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::rc::Rc;

mod active_installs;
pub mod activity_page;
pub mod downloads_page;
pub mod models_page;
pub mod overview_page;
pub mod permissions_page;
pub mod runtimes_page;

#[derive(Clone)]
struct LiveList<V, K = String> {
    list: gtk4::ListBox,
    rows: Rc<RefCell<HashMap<K, (gtk4::ListBoxRow, V)>>>,
}

impl<V, K: Eq + Hash> LiveList<V, K> {
    fn new(list: &gtk4::ListBox) -> Self {
        Self {
            list: list.clone(),
            rows: Rc::default(),
        }
    }

    fn is_empty(&self) -> bool {
        self.rows.borrow().is_empty()
    }

    fn refresh<T>(
        &self,
        items: Vec<(K, T)>,
        mut create: impl FnMut(&T) -> (gtk4::ListBoxRow, V),
        mut update: impl FnMut(&V, &T),
    ) {
        use gtk4::prelude::*;
        let keys: HashSet<_> = items.iter().map(|(key, _)| key).collect();
        let mut rows = self.rows.borrow_mut();
        rows.retain(|key, (row, _)| {
            if keys.contains(key) {
                return true;
            }
            self.list.remove(row);
            false
        });
        for (index, (key, item)) in items.into_iter().enumerate() {
            let (row, view) = rows.entry(key).or_insert_with(|| create(&item));
            if row.parent().is_none() {
                self.list.insert(row, index as i32);
            } else if row.index() != index as i32 {
                self.list.remove(row);
                self.list.insert(row, index as i32);
            }
            update(view, &item);
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct OperationQueue {
    last_operation: Rc<Cell<Option<glib::JoinHandle<()>>>>,
}

impl OperationQueue {
    pub(super) fn submit(&self, operation: impl Future<Output = ()> + 'static) {
        let previous = self.last_operation.take();
        let current = glib::spawn_future_local(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            operation.await;
        });
        self.last_operation.set(Some(current));
    }
}

#[derive(Clone, Default)]
struct RefreshGeneration(std::rc::Rc<std::cell::Cell<u64>>);

impl RefreshGeneration {
    fn begin(&self) -> u64 {
        let next = self.0.get().wrapping_add(1);
        self.0.set(next);
        next
    }

    fn is_current(&self, generation: u64) -> bool {
        self.0.get() == generation
    }
}

pub(super) fn install_is_terminal_status(status: &str) -> bool {
    status.starts_with("Failed:") || status == "Completed"
}

pub(super) fn source_label(source: &str) -> &'static str {
    match source {
        "system" => "System",
        "user" => "User",
        _ => "Unknown source",
    }
}

fn format_bytes(bytes: i64) -> String {
    let bytes = bytes.max(0);
    for (unit, divisor) in [
        ("TB", 1_000_000_000_000),
        ("GB", 1_000_000_000),
        ("MB", 1_000_000),
        ("KB", 1_000),
    ] {
        if bytes >= divisor {
            return format!("{:.1} {unit}", bytes as f64 / divisor as f64);
        }
    }
    format!("{bytes} B")
}

fn installed_size(bytes: i64) -> String {
    if bytes <= 0 {
        return "unknown size".to_string();
    }
    format_bytes(bytes)
}

pub(super) fn format_speed(bytes_per_second: i64) -> String {
    let bytes_per_second = bytes_per_second as f64;
    if bytes_per_second >= 1_000_000_000.0 {
        format!("{:.1} GB/s", bytes_per_second / 1_000_000_000.0)
    } else if bytes_per_second >= 1_000_000.0 {
        format!("{:.1} MB/s", bytes_per_second / 1_000_000.0)
    } else if bytes_per_second >= 1_000.0 {
        format!("{:.1} KB/s", bytes_per_second / 1_000.0)
    } else {
        format!("{} B/s", bytes_per_second as i64)
    }
}

pub(super) fn format_duration(seconds: i64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {}m", seconds / 3600, (seconds % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::TestCase;
    use hegel::generators as gs;

    #[hegel::test]
    fn install_terminal_status_matches_generated_states(tc: TestCase) {
        let status = tc.draw(gs::sampled_from(vec![
            "Completed".to_string(),
            "Failed: network unavailable".to_string(),
            "Downloading model.gguf...".to_string(),
            "Preparing runtime image...".to_string(),
        ]));

        assert_eq!(
            install_is_terminal_status(&status),
            status == "Completed" || status.starts_with("Failed:")
        );
    }

    #[hegel::test]
    fn source_label_maps_generated_known_sources(tc: TestCase) {
        let (source, label) = tc.draw(gs::sampled_from(vec![
            ("system", "System"),
            ("user", "User"),
            ("other", "Unknown source"),
        ]));

        assert_eq!(source_label(source), label);
    }

    #[hegel::test]
    fn format_duration_uses_expected_generated_unit(tc: TestCase) {
        let seconds = tc.draw(gs::integers::<i64>().min_value(0).max_value(24 * 60 * 60));
        let formatted = format_duration(seconds);

        if seconds < 60 {
            assert_eq!(formatted, format!("{seconds}s"));
        } else if seconds < 3600 {
            assert_eq!(formatted, format!("{}m {}s", seconds / 60, seconds % 60));
        } else {
            assert_eq!(
                formatted,
                format!("{}h {}m", seconds / 3600, (seconds % 3600) / 60)
            );
        }
    }

    #[hegel::test]
    fn format_speed_uses_expected_generated_unit(tc: TestCase) {
        let bytes_per_second = tc.draw(gs::integers::<i64>().min_value(0).max_value(2_000_000_000));
        let formatted = format_speed(bytes_per_second);

        if bytes_per_second >= 1_000_000_000 {
            assert!(formatted.ends_with(" GB/s"));
        } else if bytes_per_second >= 1_000_000 {
            assert!(formatted.ends_with(" MB/s"));
        } else if bytes_per_second >= 1_000 {
            assert!(formatted.ends_with(" KB/s"));
        } else {
            assert_eq!(formatted, format!("{bytes_per_second} B/s"));
        }
    }
}
