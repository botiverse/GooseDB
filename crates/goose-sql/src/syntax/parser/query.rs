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
    pub(super) fn query(&mut self) -> Result<Query> {
        self.nested(|p| {
            let with = if p.eat("WITH") {
                let recursive = p.eat("RECURSIVE");
                let cte_tables = p.list(|p| {
                    let alias = p.alias(false)?;
                    p.expect("AS")?;
                    p.expect("(")?;
                    let query = Box::new(p.query()?);
                    p.expect(")")?;
                    Ok(Cte {
                        alias,
                        query,
                        from: None,
                        materialized: None,
                        closing_paren_token: AttachedToken::empty(),
                    })
                })?;
                Some(With {
                    recursive,
                    cte_tables,
                    with_token: AttachedToken::empty(),
                })
            } else {
                None
            };
            let body = p.set_expr(0)?;
            let mut query = bare_query(body);
            query.with = with;
            if p.eat("ORDER") {
                p.expect("BY")?;
                query.order_by = Some(OrderBy {
                    kind: OrderByKind::Expressions(p.list(Self::order)?),
                    interpolate: None,
                })
            }
            let limit = if p.eat("LIMIT") {
                if p.eat("ALL") {
                    None
                } else {
                    Some(p.expr()?)
                }
            } else {
                None
            };
            let offset = if p.eat("OFFSET") {
                Some(Offset {
                    value: p.expr()?,
                    rows: if p.eat("ROWS") {
                        OffsetRows::Rows
                    } else if p.eat("ROW") {
                        OffsetRows::Row
                    } else {
                        OffsetRows::None
                    },
                })
            } else {
                None
            };
            if limit.is_some() || offset.is_some() {
                query.limit_clause = Some(LimitClause::LimitOffset {
                    limit,
                    offset,
                    limit_by: vec![],
                })
            }
            Ok(query)
        })
    }
    fn set_expr(&mut self, min: u8) -> Result<SetExpr> {
        let mut left = if self.eat("SELECT") {
            SetExpr::Select(Box::new(self.select()?))
        } else if self.eat("VALUES") {
            let rows = self.list(|p| {
                p.expect("(")?;
                let row = p.list(Self::expr)?;
                p.expect(")")?;
                Ok(Parens::with_empty_span(row))
            })?;
            SetExpr::Values(Values {
                explicit_row: false,
                value_keyword: false,
                rows,
            })
        } else if self.eat("(") {
            let q = self.query()?;
            self.expect(")")?;
            SetExpr::Query(Box::new(q))
        } else {
            return Err(self.error("Expected SELECT, VALUES or a subquery"));
        };
        loop {
            let (prec, op) = if self.at("UNION") {
                (1, SetOperator::Union)
            } else if self.at("EXCEPT") {
                (1, SetOperator::Except)
            } else if self.at("INTERSECT") {
                (2, SetOperator::Intersect)
            } else {
                break;
            };
            if prec < min {
                break;
            }
            self.pos += 1;
            let set_quantifier = if self.eat("ALL") {
                SetQuantifier::All
            } else if self.eat("DISTINCT") {
                SetQuantifier::Distinct
            } else {
                SetQuantifier::None
            };
            let right = self.set_expr(prec + 1)?;
            left = SetExpr::SetOperation {
                left: Box::new(left),
                op,
                set_quantifier,
                right: Box::new(right),
            };
        }
        Ok(left)
    }
    fn select(&mut self) -> Result<Select> {
        let distinct = if self.eat("DISTINCT") {
            Some(Distinct::Distinct)
        } else if self.eat("ALL") {
            Some(Distinct::All)
        } else {
            None
        };
        let projection = self.list(Self::item)?;
        let from = if self.eat("FROM") {
            self.list(Self::joined)?
        } else {
            vec![]
        };
        let selection = if self.eat("WHERE") {
            Some(self.expr()?)
        } else {
            None
        };
        let group_by = if self.eat("GROUP") {
            self.expect("BY")?;
            if self.eat("ALL") {
                GroupByExpr::All(vec![])
            } else {
                GroupByExpr::Expressions(self.list(Self::group_key)?, vec![])
            }
        } else {
            GroupByExpr::Expressions(vec![], vec![])
        };
        let having = if self.eat("HAVING") {
            Some(self.expr()?)
        } else {
            None
        };
        let qualify = if self.eat("QUALIFY") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(Select {
            projection,
            from,
            selection,
            group_by,
            having,
            distinct,
            qualify,
            select_token: AttachedToken::empty(),
            optimizer_hints: vec![],
            select_modifiers: None,
            top: None,
            top_before_distinct: false,
            exclude: None,
            into: None,
            lateral_views: vec![],
            prewhere: None,
            connect_by: vec![],
            cluster_by: vec![],
            distribute_by: vec![],
            sort_by: vec![],
            named_window: vec![],
            window_before_qualify: false,
            value_table_mode: None,
            flavor: SelectFlavor::Standard,
        })
    }
    pub(super) fn item(&mut self) -> Result<SelectItem> {
        if self.eat("*") {
            return Ok(SelectItem::Wildcard(WildcardAdditionalOptions::default()));
        }
        let start = self.pos;
        if self
            .peek()
            .is_some_and(|t| matches!(t.kind, Kind::Word | Kind::Identifier))
        {
            let names = self.name()?;
            if self.eat(".") && self.eat("*") {
                return Ok(SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(names.into()),
                    WildcardAdditionalOptions::default(),
                ));
            }
            self.pos = start;
        }
        let expr = self.expr()?;
        if self.eat("AS") || self.can_alias() {
            Ok(SelectItem::ExprWithAlias {
                expr,
                alias: self.ident()?,
            })
        } else {
            Ok(SelectItem::UnnamedExpr(expr))
        }
    }
    fn can_alias(&self) -> bool {
        let Some(t) = self.peek() else { return false };
        t.kind == Kind::Identifier
            || (t.kind == Kind::Word
                && ![
                    "AS",
                    "FROM",
                    "WHERE",
                    "GROUP",
                    "HAVING",
                    "QUALIFY",
                    "WINDOW",
                    "ORDER",
                    "LIMIT",
                    "OFFSET",
                    "FETCH",
                    "UNION",
                    "INTERSECT",
                    "EXCEPT",
                    "JOIN",
                    "INNER",
                    "LEFT",
                    "RIGHT",
                    "FULL",
                    "CROSS",
                    "SEMI",
                    "ANTI",
                    "ASOF",
                    "ON",
                    "USING",
                    "TABLESAMPLE",
                    "VERSION",
                    "FOR",
                    "WITH",
                    "INTO",
                    "FILTER",
                    "OVER",
                    "ASC",
                    "DESC",
                    "NULLS",
                    "PARTITION",
                    "SETTINGS",
                    "FORMAT",
                    "MATCH_CONDITION",
                    "PIVOT",
                    "UNPIVOT",
                    "PREWHERE",
                    "LATERAL",
                    "NATURAL",
                    "CLUSTER",
                    "DISTRIBUTE",
                    "SORT",
                    "CONNECT",
                    "RETURNING",
                    "END",
                    "WHEN",
                    "ELSE",
                    "THEN",
                ]
                .iter()
                .any(|kw| t.word(kw)))
    }
    fn alias(&mut self, explicit: bool) -> Result<TableAlias> {
        let name = self.ident()?;
        let columns = if self.eat("(") {
            let cols = self.list(|p| {
                Ok(TableAliasColumnDef {
                    name: p.ident()?,
                    data_type: None,
                })
            })?;
            self.expect(")")?;
            cols
        } else {
            vec![]
        };
        Ok(TableAlias {
            explicit,
            name,
            columns,
            at: None,
        })
    }
    fn opt_alias(&mut self) -> Result<Option<TableAlias>> {
        let explicit = self.eat("AS");
        if explicit || self.can_alias() {
            self.alias(explicit).map(Some)
        } else {
            Ok(None)
        }
    }
    fn starts_parenthesized_set(&self) -> bool {
        if !self.at("(") {
            return false;
        }
        let mut depth = 0;
        for (i, token) in self.tokens[self.pos..].iter().enumerate() {
            match token.text {
                "(" => depth += 1,
                ")" => {
                    depth -= 1;
                    if depth == 0 {
                        return self.tokens.get(self.pos + i + 1).is_some_and(|t| {
                            ["EXCEPT", "INTERSECT", "UNION"].iter().any(|k| t.word(k))
                        });
                    }
                }
                _ => {}
            }
        }
        false
    }
    fn relation(&mut self) -> Result<TableFactor> {
        if self.eat("(") {
            if self.query_start() || self.starts_parenthesized_set() {
                let subquery = Box::new(self.query()?);
                self.expect(")")?;
                return Ok(TableFactor::Derived {
                    lateral: false,
                    subquery,
                    alias: self.opt_alias()?,
                    sample: None,
                });
            }
            let table_with_joins = Box::new(self.nested(Self::joined)?);
            self.expect(")")?;
            return Ok(TableFactor::NestedJoin {
                table_with_joins,
                alias: self.opt_alias()?,
            });
        }
        if self.eat("UNNEST") {
            self.expect("(")?;
            let array_exprs = self.list(Self::expr)?;
            self.expect(")")?;
            let with_ordinality = self.eat("WITH");
            if with_ordinality {
                self.expect("ORDINALITY")?
            }
            let alias = self.opt_alias()?;
            return Ok(TableFactor::UNNEST {
                alias,
                array_exprs,
                with_ordinality,
                with_offset: false,
                with_offset_alias: None,
            });
        }
        let name = self.name()?.into();
        let args = if self.eat("(") {
            Some(TableFunctionArgs {
                args: if self.eat(")") {
                    vec![]
                } else {
                    let args =
                        self.list(|p| Ok(FunctionArg::Unnamed(FunctionArgExpr::Expr(p.expr()?))))?;
                    self.expect(")")?;
                    args
                },
                settings: None,
            })
        } else {
            None
        };
        Ok(TableFactor::Table {
            name,
            args,
            alias: self.opt_alias()?,
            with_hints: vec![],
            version: None,
            with_ordinality: false,
            partitions: vec![],
            json_path: None,
            sample: None,
            index_directives: vec![],
            inheritance: None,
        })
    }
    fn joined(&mut self) -> Result<TableWithJoins> {
        let relation = self.relation()?;
        let mut joins = vec![];
        loop {
            let make: fn(JoinConstraint) -> JoinOperator = if self.at("JOIN") {
                JoinOperator::Join
            } else if self.eat("INNER") {
                JoinOperator::Inner
            } else if self.eat("LEFT") {
                if self.eat("SEMI") {
                    JoinOperator::LeftSemi
                } else if self.eat("ANTI") {
                    JoinOperator::LeftAnti
                } else if self.eat("OUTER") {
                    JoinOperator::LeftOuter
                } else {
                    JoinOperator::Left
                }
            } else if self.eat("RIGHT") {
                if self.eat("OUTER") {
                    JoinOperator::RightOuter
                } else {
                    JoinOperator::Right
                }
            } else if self.eat("FULL") {
                self.eat("OUTER");
                JoinOperator::FullOuter
            } else if self.eat("CROSS") {
                JoinOperator::CrossJoin
            } else if self.eat("SEMI") {
                JoinOperator::Semi
            } else if self.eat("ANTI") {
                JoinOperator::Anti
            } else {
                break;
            };
            self.expect("JOIN")?;
            let relation = self.relation()?;
            let constraint = if self.eat("ON") {
                JoinConstraint::On(self.expr()?)
            } else if self.eat("USING") {
                self.expect("(")?;
                let columns = self.list(|p| Ok(p.name()?.into()))?;
                self.expect(")")?;
                JoinConstraint::Using(columns)
            } else {
                JoinConstraint::None
            };
            joins.push(Join {
                relation,
                global: false,
                join_operator: make(constraint),
            });
        }
        Ok(TableWithJoins { relation, joins })
    }
    fn group_key(&mut self) -> Result<Expr> {
        let group = self.at("GROUPING")
            && self
                .tokens
                .get(self.pos + 1)
                .is_some_and(|t| t.word("SETS"));
        if !group && !self.at("ROLLUP") && !self.at("CUBE") {
            return self.expr();
        }
        let cube = self.at("CUBE");
        self.pos += if group { 2 } else { 1 };
        self.expect("(")?;
        let sets = self.list(|p| {
            if p.eat("(") {
                if p.eat(")") {
                    return Ok(vec![]);
                }
                let items = p.list(Self::expr)?;
                p.expect(")")?;
                Ok(items)
            } else {
                Ok(vec![p.expr()?])
            }
        })?;
        self.expect(")")?;
        Ok(if group {
            Expr::GroupingSets(sets)
        } else if cube {
            Expr::Cube(sets)
        } else {
            Expr::Rollup(sets)
        })
    }
    pub(super) fn order(&mut self) -> Result<OrderByExpr> {
        let expr = self.expr()?;
        let sort = if self.eat("DESC") {
            Some(OrderBySort::Desc)
        } else if self.eat("ASC") {
            Some(OrderBySort::Asc)
        } else {
            None
        };
        let nulls_first = if self.eat("NULLS") {
            if self.eat("FIRST") {
                Some(true)
            } else {
                self.expect("LAST")?;
                Some(false)
            }
        } else {
            None
        };
        Ok(OrderByExpr {
            expr,
            options: OrderByOptions { sort, nulls_first },
            with_fill: None,
        })
    }
}
