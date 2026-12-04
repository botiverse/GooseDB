// Copyright 2026 GooseDB Developers
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use goose_dataframe::SessionContext;
use goose_dataframe::SqlOutput;

use crate::sql_fixture::SqlFixture;

#[test]
fn sql_optimizer_plans() {
    let ctx = SessionContext::new();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/optimizer");
    let mut queries = BTreeSet::new();
    let mut snapshots = BTreeSet::new();
    for entry in fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let files = match path.extension().and_then(|s| s.to_str()) {
            Some("sql") => &mut queries,
            Some("snap") => &mut snapshots,
            _ => continue,
        };
        files.insert(path.file_stem().unwrap().to_str().unwrap().to_owned());
    }
    assert!(
        !queries.is_empty(),
        "no optimizer SQL fixtures in {}",
        dir.display()
    );
    assert_eq!(
        queries, snapshots,
        "each optimizer .sql must have one matching .snap"
    );
    for name in queries {
        let sql = fs::read_to_string(dir.join(format!("{name}.sql"))).unwrap();
        let SqlOutput::Explain(tree) = ctx.fixture_output(&format!("EXPLAIN {sql}")).unwrap()
        else {
            panic!("expected a plan for {name}")
        };
        insta::with_settings!({ snapshot_path => "../../../../tests/optimizer", prepend_module_to_snapshot => false, omit_expression => true }, {
            insta::assert_snapshot!(name, tree);
        });
    }
}
