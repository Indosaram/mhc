//! Port of pi-eni `index.ts` `Picker` / `showPicker`: the `/eni` style and mode picker overlay.
//!
//! DIVERGENCE(pi-eni/index.ts): upstream's `Picker` owns its own box drawing and starts the fuzzy
//! filter on every keystroke. The port renders through `SelectList` (the same component the built-in
//! pickers use) so keybindings, the selected-row cursor and scroll indicators match the rest of mhc,
//! and page jumps are skipped because `maho_tui` has no `getSelectPageIndex` equivalent.

use std::rc::Rc;

use maho_interactive::theme::{Theme, ThemeColor};
use maho_tui::{
    components::{
        input::{Input, InputOptions},
        select_list::{SelectItem, SelectList, SelectListLayoutOptions, SelectListTheme},
    },
    fuzzy::fuzzy_filter,
    keybindings::get_keybindings,
    tui::{Component, Focusable},
};

pub const MAX_VISIBLE: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerItem {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
    pub group: String,
}

pub struct Picker {
    title: String,
    input: Input,
    all: Rc<Vec<PickerItem>>,
    filtered: Rc<Vec<PickerItem>>,
    list: SelectList,
    theme: Theme,
    done: Rc<dyn Fn(Option<String>)>,
    focused: bool,
}

impl Picker {
    pub fn new(
        title: String,
        items: Vec<PickerItem>,
        theme: Theme,
        done: Rc<dyn Fn(Option<String>)>,
    ) -> Self {
        let all = Rc::new(items);
        let filtered = Rc::clone(&all);
        let list = build_list(&filtered, &theme, Rc::clone(&done));
        Self {
            title,
            input: Input::new(InputOptions::default()),
            all,
            filtered,
            list,
            theme,
            done,
            focused: false,
        }
    }

    pub fn filter_value(&self) -> &str {
        self.input.get_value()
    }

    pub fn visible_items(&self) -> &[PickerItem] {
        &self.filtered
    }
}

fn build_list(
    items: &Rc<Vec<PickerItem>>,
    theme: &Theme,
    done: Rc<dyn Fn(Option<String>)>,
) -> SelectList {
    let rows = items
        .iter()
        .map(|item| SelectItem {
            value: item.value.clone(),
            label: item.label.clone(),
            description: hint(item),
        })
        .collect::<Vec<_>>();
    let accent = theme.clone();
    let muted = theme.clone();
    let dim = theme.clone();
    let warning = theme.clone();
    let mut list = SelectList::new(
        rows,
        MAX_VISIBLE,
        SelectListTheme {
            selected_prefix: Rc::new(move |text| accent.fg(ThemeColor::Accent, text)),
            selected_text: Rc::new(str::to_owned),
            description: Rc::new(move |text| muted.fg(ThemeColor::Muted, text)),
            scroll_info: Rc::new(move |text| dim.fg(ThemeColor::Dim, text)),
            no_match: Rc::new(move |text| {
                warning.fg(ThemeColor::Warning, &text.replace("commands", "styles"))
            }),
            render_row: None,
        },
        SelectListLayoutOptions::default(),
    );
    let on_select = Rc::clone(&done);
    list.on_select = Some(Box::new(move |item| on_select(Some(item.value.clone()))));
    list.on_cancel = Some(Box::new(move || done(None)));
    list
}

/// Upstream `hint`: the group and the item's own note, whichever are present.
fn hint(item: &PickerItem) -> Option<String> {
    let parts = [Some(item.group.as_str()), item.description.as_deref()]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    (!parts.is_empty()).then(|| parts.join(" \u{b7} "))
}

/// Upstream `filterItems`: every item carries `value label group description`, and the fuzzy filter
/// runs over that joined string.
fn filter_items(items: &[PickerItem], query: &str) -> Vec<PickerItem> {
    fuzzy_filter(items, query, |item| {
        format!(
            "{} {} {} {}",
            item.value,
            item.label,
            item.group,
            item.description.clone().unwrap_or_default()
        )
    })
}

impl Focusable for Picker {
    fn focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, value: bool) {
        self.focused = value;
        self.input.set_focused(value);
    }
}

impl Component for Picker {
    fn render(&mut self, width: usize) -> Vec<String> {
        let border = self
            .theme
            .fg(ThemeColor::Accent, &"\u{2500}".repeat(width.max(1)));
        let mut lines = vec![
            border.clone(),
            format!(
                "{}{}",
                self.theme.fg(
                    ThemeColor::Accent,
                    &self.theme.bold(&format!(" {}", self.title))
                ),
                self.theme.fg(
                    ThemeColor::Dim,
                    &format!(" {}/{} items", self.filtered.len(), self.all.len())
                )
            ),
        ];
        lines.extend(self.input.render(width));
        lines.extend(self.list.render(width));
        lines.push(self.theme.fg(
            ThemeColor::Dim,
            " Type to filter \u{2022} \u{2191}\u{2193} navigate \u{2022} enter select \u{2022} esc close",
        ));
        lines.push(border);
        lines
    }

    fn handle_input(&mut self, data: &str) {
        let keys = get_keybindings();
        if [
            "tui.select.up",
            "tui.select.down",
            "tui.select.confirm",
            "tui.select.cancel",
        ]
        .iter()
        .any(|action| keys.matches(data, action))
        {
            self.list.handle_input(data);
            return;
        }
        let before = self.input.get_value().to_owned();
        self.input.handle_input(data);
        if before != self.input.get_value() {
            self.filtered = Rc::new(filter_items(&self.all, self.input.get_value()));
            self.list = build_list(&self.filtered, &self.theme, Rc::clone(&self.done));
        }
    }

    fn has_input_handler(&self) -> bool {
        true
    }

    fn invalidate(&mut self) {
        self.input.invalidate();
        self.list.invalidate();
    }

    fn focusable_get(&self) -> Option<bool> {
        Some(self.focused)
    }

    fn focusable_set(&mut self, value: bool) {
        self.set_focused(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items() -> Vec<PickerItem> {
        vec![
            PickerItem {
                value: "auto".into(),
                label: "auto".into(),
                description: Some("classifier decides".into()),
                group: "mode".into(),
            },
            PickerItem {
                value: "lime".into(),
                label: "\u{1f34b} lime".into(),
                description: Some("ENI lineage".into()),
                group: "style".into(),
            },
            PickerItem {
                value: "loki".into(),
                label: "\u{1f31a} loki".into(),
                description: Some("hex".into()),
                group: "style".into(),
            },
        ]
    }

    #[test]
    fn filter_matches_value_label_group_and_description() {
        let all = items();
        assert_eq!(filter_items(&all, "lime").len(), 1);
        assert_eq!(filter_items(&all, "hex").len(), 1);
        assert_eq!(filter_items(&all, "mode").len(), 1);
        assert_eq!(filter_items(&all, "").len(), 3);
        assert!(filter_items(&all, "zzz").is_empty());
    }

    #[test]
    fn empty_query_keeps_upstream_order() {
        let all = items();
        let filtered = filter_items(&all, "   ");
        assert_eq!(
            filtered
                .iter()
                .map(|item| item.value.as_str())
                .collect::<Vec<_>>(),
            ["auto", "lime", "loki"]
        );
    }
}
