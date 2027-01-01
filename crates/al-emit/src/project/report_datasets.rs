//! The standard symbol index flattens report datasets to table names. Keep
//! the hierarchy during the same package read for report extension anchors.
use crate::symbol_reference::{BaseDataItem, BaseDataItems};
use al_symbols::model::DataItemJson;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct ReportDatasets {
    reports: HashSet<String>,
    ambiguous: HashSet<String>,
    tables: HashMap<String, Option<String>>,
    items: HashMap<(String, String), (String, BaseDataItem)>,
}

fn module_key(id: &str) -> String {
    id.trim_matches(['{', '}'])
        .replace('-', "")
        .to_ascii_lowercase()
}

impl ReportDatasets {
    pub(super) fn table(&mut self, module: &str, name: &str) {
        self.tables
            .entry(name.to_lowercase())
            .and_modify(|entry| *entry = None)
            .or_insert_with(|| Some(module_key(module)));
    }

    pub(super) fn report(&mut self, module: &str, name: &str, items: &[DataItemJson]) {
        let report = name.to_lowercase();
        if !self.reports.insert(report.clone()) {
            self.ambiguous.insert(report);
            return;
        }
        self.collect(&module_key(module), &report, items, None, 0);
    }

    fn collect(
        &mut self,
        module: &str,
        report: &str,
        items: &[DataItemJson],
        owner: Option<&str>,
        depth: usize,
    ) {
        for item in items {
            let (app, table) = item.table_reference();
            let anchor = BaseDataItem {
                table: table.to_lowercase(),
                owner: owner.map(str::to_owned),
                depth,
            };
            let key = (report.to_owned(), item.name.to_lowercase());
            if item.name.is_empty()
                || self
                    .items
                    .insert(key, (app.unwrap_or_else(|| module.to_owned()), anchor))
                    .is_some()
            {
                self.ambiguous.insert(report.to_owned());
                return;
            }
            self.collect(
                module,
                report,
                &item.data_items,
                Some(&item.name),
                depth + 1,
            );
        }
    }

    pub(super) fn finish(self) -> BaseDataItems {
        self.items
            .into_iter()
            .filter_map(|(key, (module, mut item))| {
                if self.ambiguous.contains(&key.0) {
                    return None;
                }
                // FieldTypes is keyed by short table name. Never take a field
                // from a different module or choose between duplicate tables.
                if self.tables.get(&item.table).and_then(Option::as_ref) != Some(&module) {
                    item.table.clear();
                }
                Some((key, item))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_anchors_do_not_guess_between_modules() {
        let items = [DataItemJson {
            name: "Detail".into(),
            related_table: "#aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa#Widget".into(),
            data_items: vec![],
        }];
        let key = ("sales".to_owned(), "detail".to_owned());
        let mut datasets = ReportDatasets::default();
        datasets.report("base", "Sales", &items);
        datasets.table("other", "Widget");
        assert!(datasets.finish()[&key].table.is_empty());

        let mut datasets = ReportDatasets::default();
        datasets.report("base", "Sales", &items);
        datasets.table("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", "Widget");
        assert_eq!(datasets.finish()[&key].table, "widget");

        let mut datasets = ReportDatasets::default();
        datasets.report("base", "Sales", &items);
        datasets.report("other", "SALES", &[]);
        assert!(datasets.finish().is_empty());
    }
}
