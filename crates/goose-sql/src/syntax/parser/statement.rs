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

use super::*;

impl Grammar<'_> {
    pub(super) fn statement(&mut self) -> Result<Statement> {
        if self.query_start() || self.at("(") {
            return Ok(Statement::Query(Box::new(self.query()?)));
        }
        if self.eat("EXPLAIN") {
            let mut analyze = false;
            let mut verbose = false;
            loop {
                if self.eat("ANALYZE") && !analyze {
                    analyze = true;
                } else if self.eat("VERBOSE") && !verbose {
                    verbose = true;
                } else {
                    break;
                }
            }
            let statement = Box::new(self.nested(Self::statement)?);
            return Ok(Statement::Explain {
                statement,
                analyze,
                verbose,
            });
        }
        if self.eat("INSERT") {
            let overwrite = self.eat("OVERWRITE");
            if !overwrite {
                self.expect("INTO")?;
            }
            self.eat("TABLE");
            let table = self.name()?.into();
            let columns = if self.at("(")
                && self.tokens.get(self.pos + 1).is_some_and(|t| {
                    !t.word("SELECT") && !t.word("WITH") && !t.word("VALUES") && t.text != "("
                }) {
                self.pos += 1;
                let items = self.list(|p| p.name().map(ObjectName::from))?;
                self.expect(")")?;
                items
            } else {
                vec![]
            };
            let source = Box::new(self.query()?);
            return Ok(Statement::Insert {
                table,
                columns,
                source,
                overwrite,
            });
        }
        if self.eat("DROP") {
            let temporary = self.eat("TEMPORARY") || self.eat("TEMP");
            self.expect("TABLE")?;
            let if_exists = self.eat("IF");
            if if_exists {
                self.expect("EXISTS")?;
            }
            let names = self.list(|p| p.name().map(ObjectName::from))?;
            let purge = self.eat("PURGE");
            return Ok(Statement::Drop {
                names,
                temporary,
                if_exists,
                purge,
            });
        }
        if self.eat("DESCRIBE") || self.eat("DESC") {
            self.eat("TABLE");
            return Ok(Statement::Describe(self.name()?.into()));
        }
        if self.eat("SHOW") {
            if self.eat("TABLES") {
                return Ok(Statement::ShowTables);
            }
            if self.eat("COLUMNS") || self.eat("FIELDS") {
                if !self.eat("FROM") {
                    self.expect("IN")?;
                }
                return Ok(Statement::Describe(self.name()?.into()));
            }
            self.name()?;
            while self.peek().is_some_and(|t| t.kind == Kind::Word) {
                self.pos += 1;
            }
            return Ok(Statement::Unsupported("Unsupported SQL statement: SHOW"));
        }
        if self.at("CREATE")
            && self
                .tokens
                .get(self.pos + 1)
                .is_some_and(|t| t.word("VIEW"))
        {
            self.pos += 2;
            self.name()?;
            self.expect("AS")?;
            self.query()?;
            return Ok(Statement::Unsupported("Unsupported SQL statement: CREATE"));
        }
        let row_write = "Row-level DELETE, UPDATE and MERGE are not supported; rewrite partitions or tables with INSERT OVERWRITE or CREATE OR REPLACE TABLE";
        let message = if self.eat("DELETE") {
            self.eat("FROM");
            self.name()?;
            if self.can_alias() {
                self.ident()?;
            }
            if self.eat("WHERE") {
                self.expr()?;
            }
            row_write
        } else if self.eat("UPDATE") {
            self.name()?;
            self.expect("SET")?;
            self.list(|p| {
                p.name()?;
                p.expect("=")?;
                p.expr()
            })?;
            if self.eat("WHERE") {
                self.expr()?;
            }
            row_write
        } else if self.eat("MERGE") {
            self.expect("INTO")?;
            self.name()?;
            self.expect("USING")?;
            self.name()?;
            self.expect("ON")?;
            self.expr()?;
            self.expect("WHEN")?;
            self.expect("MATCHED")?;
            self.expect("THEN")?;
            self.expect("UPDATE")?;
            self.expect("SET")?;
            self.list(|p| {
                p.name()?;
                p.expect("=")?;
                p.expr()
            })?;
            row_write
        } else if self.eat("ALTER") {
            self.expect("TABLE")?;
            self.name()?;
            self.expect("ADD")?;
            self.eat("COLUMN");
            self.ident()?;
            self.ty()?;
            "ALTER DDL is not supported; recreate the table with CREATE OR REPLACE TABLE"
        } else if self.eat("TRUNCATE") {
            self.eat("TABLE");
            self.name()?;
            "TRUNCATE is not supported; replace the table with INSERT OVERWRITE or CREATE OR REPLACE TABLE"
        } else {
            if self.eat("BEGIN") || self.eat("COMMIT") || self.eat("ROLLBACK") {
                self.eat("TRANSACTION");
            } else if self.eat("START") {
                self.expect("TRANSACTION")?;
            } else if self.eat("SAVEPOINT") {
                self.ident()?;
            } else if self.eat("RELEASE") {
                self.eat("SAVEPOINT");
                self.ident()?;
            } else {
                return Err(self.error("Expected a GooseDB statement"));
            }
            "Multi-statement transactions are not supported; each statement commits atomically"
        };
        Ok(Statement::Unsupported(message))
    }
}
