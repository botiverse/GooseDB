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
    pub(super) fn expr(&mut self) -> Result<Expr> {
        self.prec(0)
    }
    pub(super) fn prec(&mut self, min: u8) -> Result<Expr> {
        self.nested(|p| {
            let mut expr = p.prefix()?;
            loop {
                if min <= 5 && p.eat("IS") {
                    let neg = p.eat("NOT");
                    if p.eat("NULL") {
                        expr = if neg {
                            Expr::IsNotNull(Box::new(expr))
                        } else {
                            Expr::IsNull(Box::new(expr))
                        };
                        continue;
                    }
                    p.expect("DISTINCT")?;
                    p.expect("FROM")?;
                    let right = Box::new(p.prec(6)?);
                    expr = if neg {
                        Expr::IsNotDistinctFrom(Box::new(expr), right)
                    } else {
                        Expr::IsDistinctFrom(Box::new(expr), right)
                    };
                    continue;
                }
                let neg = min <= 5
                    && p.at("NOT")
                    && p.tokens.get(p.pos + 1).is_some_and(|t| {
                        ["IN", "BETWEEN", "LIKE", "ILIKE"].iter().any(|k| t.word(k))
                    });
                if neg {
                    p.pos += 1;
                }
                if min <= 5 && p.eat("BETWEEN") {
                    let low = Box::new(p.prec(6)?);
                    p.expect("AND")?;
                    let high = Box::new(p.prec(6)?);
                    expr = Expr::Between {
                        expr: Box::new(expr),
                        negated: neg,
                        low,
                        high,
                    };
                    continue;
                }
                if min <= 5 && p.eat("IN") {
                    p.expect("(")?;
                    let target = if p.query_start() {
                        InTarget::Subquery(Box::new(p.query()?))
                    } else {
                        InTarget::List(p.list(Self::expr)?)
                    };
                    p.expect(")")?;
                    expr = Expr::In {
                        global: false,
                        expr: Box::new(expr),
                        negated: neg,
                        target,
                    };
                    continue;
                }
                if min <= 5 && (p.at("LIKE") || p.at("ILIKE")) {
                    let insensitive = p.at("ILIKE");
                    p.pos += 1;
                    let pattern = Box::new(p.prec(6)?);
                    let escape_char = if p.eat("ESCAPE") {
                        Some(Box::new(p.prec(6)?))
                    } else {
                        None
                    };
                    expr = if insensitive {
                        Expr::ILike {
                            negated: neg,
                            any: false,
                            expr: Box::new(expr),
                            pattern,
                            escape_char,
                        }
                    } else {
                        Expr::Like {
                            negated: neg,
                            any: false,
                            expr: Box::new(expr),
                            pattern,
                            escape_char,
                        }
                    };
                    continue;
                }
                if p.eat("[") {
                    let mut chain = vec![AccessExpr::Subscript(p.subscript()?)];
                    loop {
                        if p.eat("[") {
                            chain.push(AccessExpr::Subscript(p.subscript()?));
                        } else if p.eat(".") {
                            chain.push(AccessExpr::Dot(Expr::Identifier(p.ident()?)));
                        } else {
                            break;
                        }
                    }
                    expr = Expr::CompoundFieldAccess {
                        root: Box::new(expr),
                        access_chain: chain,
                    };
                    continue;
                }
                if p.eat("::") {
                    expr = Expr::Cast {
                        kind: CastKind::DoubleColon,
                        expr: Box::new(expr),
                        data_type: p.ty()?,
                        format: None,
                    };
                    continue;
                }
                let Some((strength, op)) = p.peek().and_then(|t| binary(t.text)) else {
                    break;
                };
                if strength < min {
                    break;
                }
                p.pos += 1;
                let right = p.prec(strength + 1)?;
                expr = Expr::BinaryOp {
                    left: Box::new(expr),
                    op,
                    right: Box::new(right),
                };
            }
            Ok(expr)
        })
    }
    fn subscript(&mut self) -> Result<Subscript> {
        let bound = |p: &mut Self| {
            if p.at(":") || p.at("]") {
                Ok(None)
            } else {
                p.expr().map(Some)
            }
        };
        let lower_bound = bound(self)?;
        let value = if self.eat(":") {
            let upper_bound = bound(self)?;
            let stride = if self.eat(":") { bound(self)? } else { None };
            Subscript::Slice {
                lower_bound,
                upper_bound,
                stride,
            }
        } else {
            Subscript::Index {
                index: lower_bound.ok_or_else(|| self.error("Expected an index"))?,
            }
        };
        self.expect("]")?;
        Ok(value)
    }
    fn prefix(&mut self) -> Result<Expr> {
        let token = self
            .peek()
            .ok_or_else(|| self.error("Expected an expression"))?;
        if self.eat("NOT") {
            if self.eat("EXISTS") {
                return self.exists(true);
            }
            return Ok(Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr: Box::new(self.prec(3)?),
            });
        }
        if self.eat("EXISTS") {
            return self.exists(false);
        }
        if self.eat("~") {
            return Ok(Expr::UnaryOp {
                op: UnaryOperator::BitwiseNot,
                expr: Box::new(self.prec(13)?),
            });
        }
        if self.at("-") || self.at("+") {
            let minus = self.eat("-");
            if !minus {
                self.pos += 1
            };
            return Ok(Expr::UnaryOp {
                op: if minus {
                    UnaryOperator::Minus
                } else {
                    UnaryOperator::Plus
                },
                expr: Box::new(self.prec(13)?),
            });
        }
        if self.eat("(") {
            if self.query_start() {
                let q = self.query()?;
                self.expect(")")?;
                return Ok(Expr::Subquery(Box::new(q)));
            }
            let values = self.list(Self::expr)?;
            self.expect(")")?;
            return Ok(if values.len() == 1 {
                Expr::Nested(Box::new(values.into_iter().next().unwrap()))
            } else {
                Expr::Tuple(values)
            });
        }
        let named_array =
            self.at("ARRAY") && self.tokens.get(self.pos + 1).is_some_and(|t| t.text == "[");
        if named_array || self.at("[") {
            self.pos += usize::from(named_array) + 1;
            let elem = if self.eat("]") {
                vec![]
            } else {
                let items = self.list(Self::expr)?;
                self.expect("]")?;
                items
            };
            return Ok(Expr::Array(Array {
                elem,
                named: named_array,
            }));
        }
        if self.eat("POSITION") {
            self.expect("(")?;
            let expr = Box::new(self.prec(6)?);
            self.expect("IN")?;
            let haystack = Box::new(self.expr()?);
            self.expect(")")?;
            return Ok(Expr::Position {
                expr,
                r#in: haystack,
            });
        }
        if self.eat("TRIM") {
            self.expect("(")?;
            let trim_where = if self.eat("BOTH") {
                Some(TrimWhereField::Both)
            } else if self.eat("LEADING") {
                Some(TrimWhereField::Leading)
            } else if self.eat("TRAILING") {
                Some(TrimWhereField::Trailing)
            } else {
                None
            };
            let first = if self.at("FROM") {
                None
            } else {
                Some(Box::new(self.expr()?))
            };
            let (trim_what, expr) = if self.eat("FROM") {
                (first, Box::new(self.expr()?))
            } else {
                (
                    None,
                    first.ok_or_else(|| self.error("Expected TRIM argument"))?,
                )
            };
            let trim_characters = if self.eat(",") {
                Some(self.list(Self::expr)?)
            } else {
                None
            };
            self.expect(")")?;
            return Ok(Expr::Trim {
                expr,
                trim_where,
                trim_what,
                trim_characters,
            });
        }
        if self.at("FLOOR") || self.at("CEIL") {
            let floor = self.eat("FLOOR");
            if !floor {
                self.pos += 1;
            }
            self.expect("(")?;
            let expr = Box::new(self.expr()?);
            let field = if self.eat("TO") {
                CeilFloorKind::DateTimeField(self.date_field()?)
            } else {
                CeilFloorKind::DateTimeField(DateTimeField::NoDateTime)
            };
            self.expect(")")?;
            return Ok(if floor {
                Expr::Floor { expr, field }
            } else {
                Expr::Ceil { expr, field }
            });
        }
        if self.eat("INTERVAL") {
            let value = Box::new(self.prec(13)?);
            let leading_field = if self.peek().is_some_and(|t| {
                ["YEAR", "MONTH", "WEEK", "DAY", "HOUR", "MINUTE", "SECOND"]
                    .iter()
                    .any(|k| t.word(k))
            }) {
                Some(self.date_field()?)
            } else {
                None
            };
            return Ok(Expr::Interval(Interval {
                value,
                leading_field,
                leading_precision: None,
                last_field: None,
                fractional_seconds_precision: None,
            }));
        }
        if self.eat("EXTRACT") {
            self.expect("(")?;
            let field = self.date_field()?;
            let syntax = if self.eat(",") {
                ExtractSyntax::Comma
            } else {
                self.expect("FROM")?;
                ExtractSyntax::From
            };
            let expr = Box::new(self.expr()?);
            self.expect(")")?;
            return Ok(Expr::Extract {
                field,
                syntax,
                expr,
            });
        }
        if self.at("SUBSTRING") || self.at("SUBSTR") {
            let shorthand = self.eat("SUBSTR");
            if !shorthand {
                self.pos += 1;
            }
            self.expect("(")?;
            let expr = Box::new(self.expr()?);
            let comma = self.at(",");
            let substring_from = if self.eat(",") || self.eat("FROM") {
                Some(Box::new(self.expr()?))
            } else {
                None
            };
            let substring_for = if self.eat(",") || self.eat("FOR") {
                Some(Box::new(self.expr()?))
            } else {
                None
            };
            self.expect(")")?;
            return Ok(Expr::Substring {
                expr,
                substring_from,
                substring_for,
                special: comma,
                shorthand,
            });
        }
        if self.eat("CASE") {
            let operand = if self.at("WHEN") {
                None
            } else {
                Some(Box::new(self.expr()?))
            };
            let mut conditions = vec![];
            self.expect("WHEN")?;
            loop {
                let condition = self.expr()?;
                self.expect("THEN")?;
                let result = self.expr()?;
                conditions.push(CaseWhen { condition, result });
                if !self.eat("WHEN") {
                    break;
                }
            }
            let else_result = if self.eat("ELSE") {
                Some(Box::new(self.expr()?))
            } else {
                None
            };
            self.expect("END")?;
            return Ok(Expr::Case {
                case_token: AttachedToken::empty(),
                end_token: AttachedToken::empty(),
                operand,
                conditions,
                else_result,
            });
        }
        if self.at("CAST") || self.at("TRY_CAST") {
            let kind = if self.eat("CAST") {
                CastKind::Cast
            } else {
                self.pos += 1;
                CastKind::TryCast
            };
            self.expect("(")?;
            let expr = Box::new(self.expr()?);
            self.expect("AS")?;
            let data_type = self.ty()?;
            self.expect(")")?;
            return Ok(Expr::Cast {
                kind,
                expr,
                data_type,
                format: None,
            });
        }
        if (self.at("DATE") || self.at("TIMESTAMP"))
            && self
                .tokens
                .get(self.pos + 1)
                .is_some_and(|t| t.kind == Kind::String)
        {
            let data_type = self.ty()?;
            let value = self
                .value()?
                .ok_or_else(|| self.error("Expected a temporal literal"))?;
            return Ok(Expr::TypedString(TypedString {
                data_type,
                value,
                uses_odbc_syntax: false,
            }));
        }
        if let Some(v) = self.value()? {
            return Ok(Expr::Value(v));
        }
        if !matches!(token.kind, Kind::Identifier | Kind::Word)
            || [
                "SELECT",
                "FROM",
                "WHERE",
                "JOIN",
                "WHEN",
                "THEN",
                "ELSE",
                "END",
                "AS",
                "LIMIT",
                "GROUP",
                "ORDER",
                "HAVING",
                "UNION",
                "INTERSECT",
                "EXCEPT",
                "DISTINCT",
                "WITH",
                "INTERVAL",
                "EXTRACT",
                "SUBSTRING",
                "TRIM",
                "OVER",
                "WINDOW",
            ]
            .iter()
            .any(|kw| token.word(kw))
        {
            return Err(self.error("Expected an expression"));
        }
        let names = self.name()?;
        if names.len() == 1
            && !self.at("(")
            && [
                "CURRENT_DATE",
                "CURRENT_TIMESTAMP",
                "USER",
                "CURRENT_USER",
                "CURRENT_TIME",
                "CURRENT_ROLE",
                "CURRENT_CATALOG",
                "SESSION_USER",
                "CURRENT_SCHEMA",
            ]
            .iter()
            .any(|k| token.word(k))
        {
            return Ok(Expr::Function(Function {
                name: names.into(),
                args: FunctionArguments::None,
                uses_odbc_syntax: false,
                parameters: FunctionArguments::None,
                within_group: vec![],
                filter: None,
                null_treatment: None,
                over: None,
            }));
        }
        if self.eat("(") {
            let duplicate_treatment = if self.eat("DISTINCT") {
                Some(DuplicateTreatment::Distinct)
            } else if self.eat("ALL") {
                Some(DuplicateTreatment::All)
            } else {
                None
            };
            let mut clauses = vec![];
            let args = if self.eat(")") {
                vec![]
            } else {
                let a = self.list(|p| p.function_argument())?;
                if self.eat("ORDER") {
                    self.expect("BY")?;
                    clauses.push(FunctionArgumentClause::OrderBy(self.list(Self::order)?));
                }
                self.expect(")")?;
                a
            };
            let within_group = if self.eat("WITHIN") {
                self.expect("GROUP")?;
                self.expect("(")?;
                self.expect("ORDER")?;
                self.expect("BY")?;
                let order = self.list(Self::order)?;
                self.expect(")")?;
                order
            } else {
                vec![]
            };
            let filter = if self.eat("FILTER") {
                self.expect("(")?;
                self.expect("WHERE")?;
                let f = self.expr()?;
                self.expect(")")?;
                Some(Box::new(f))
            } else {
                None
            };
            let null_treatment = if self.eat("IGNORE") {
                self.expect("NULLS")?;
                Some(NullTreatment::IgnoreNulls)
            } else if self.eat("RESPECT") {
                self.expect("NULLS")?;
                Some(NullTreatment::RespectNulls)
            } else {
                None
            };
            return Ok(Expr::Function(Function {
                name: names.into(),
                args: FunctionArguments::List(FunctionArgumentList {
                    duplicate_treatment,
                    args,
                    clauses,
                }),
                uses_odbc_syntax: false,
                parameters: FunctionArguments::None,
                within_group,
                filter,
                null_treatment,
                over: if self.eat("OVER") {
                    Some(self.window()?)
                } else {
                    None
                },
            }));
        }
        Ok(if names.len() == 1 {
            Expr::Identifier(names.into_iter().next().unwrap())
        } else {
            Expr::CompoundIdentifier(names)
        })
    }
    pub(super) fn function_argument(&mut self) -> Result<FunctionArg> {
        if self.eat("*") {
            return Ok(FunctionArg::Unnamed(FunctionArgExpr::Wildcard));
        }
        if self
            .peek()
            .is_some_and(|t| matches!(t.kind, Kind::Word | Kind::Identifier))
            && self
                .tokens
                .get(self.pos + 1)
                .is_some_and(|t| matches!(t.text, "=>" | ":="))
        {
            let name = self.ident()?;
            let operator = if self.eat("=>") {
                FunctionArgOperator::RightArrow
            } else {
                self.expect(":=")?;
                FunctionArgOperator::Assignment
            };
            return Ok(FunctionArg::Named {
                name,
                operator,
                arg: FunctionArgExpr::Expr(self.expr()?),
            });
        }
        Ok(FunctionArg::Unnamed(FunctionArgExpr::Expr(self.expr()?)))
    }
    fn date_field(&mut self) -> Result<DateTimeField> {
        let pos = self.pos;
        let id = self.ident()?;
        use DateTimeField as D;
        let field = match id.value.to_ascii_uppercase().as_str() {
            "YEAR" => D::Year,
            "MONTH" => D::Month,
            "DAY" => D::Day,
            "WEEK" => D::Week(None),
            "HOUR" => D::Hour,
            "MINUTE" => D::Minute,
            "SECOND" => D::Second,
            "QUARTER" => D::Quarter,
            "DOW" => D::Dow,
            "ISODOW" => D::Isodow,
            "MILLISECOND" => D::Millisecond,
            "MICROSECOND" => D::Microsecond,
            "DOY" => D::Doy,
            "EPOCH" => D::Epoch,
            _ => {
                self.pos = pos;
                return Err(self.error("Expected a date or time field"));
            }
        };
        Ok(field)
    }
    pub(super) fn window(&mut self) -> Result<WindowType> {
        if !self.eat("(") {
            return Ok(WindowType::NamedWindow(self.ident()?));
        }
        let window_name = if !self.at("PARTITION")
            && !self.at("ORDER")
            && !self.at("ROWS")
            && !self.at("RANGE")
            && !self.at("GROUPS")
            && !self.at(")")
        {
            Some(self.ident()?)
        } else {
            None
        };
        let partition_by = if self.eat("PARTITION") {
            self.expect("BY")?;
            self.list(Self::expr)?
        } else {
            vec![]
        };
        let order_by = if self.eat("ORDER") {
            self.expect("BY")?;
            self.list(Self::order)?
        } else {
            vec![]
        };
        let units = if self.eat("ROWS") {
            Some(WindowFrameUnits::Rows)
        } else if self.eat("RANGE") {
            Some(WindowFrameUnits::Range)
        } else if self.eat("GROUPS") {
            Some(WindowFrameUnits::Groups)
        } else {
            None
        };
        let window_frame = if let Some(units) = units {
            let between = self.eat("BETWEEN");
            let start_bound = self.bound()?;
            let end_bound = if between {
                self.expect("AND")?;
                Some(self.bound()?)
            } else {
                None
            };
            Some(WindowFrame {
                units,
                start_bound,
                end_bound,
            })
        } else {
            None
        };
        self.expect(")")?;
        Ok(WindowType::WindowSpec(WindowSpec {
            window_name,
            partition_by,
            order_by,
            window_frame,
        }))
    }
    fn bound(&mut self) -> Result<WindowFrameBound> {
        if self.eat("CURRENT") {
            self.expect("ROW")?;
            return Ok(WindowFrameBound::CurrentRow);
        }
        let n = if self.eat("UNBOUNDED") {
            None
        } else {
            Some(Box::new(self.expr()?))
        };
        if self.eat("PRECEDING") {
            Ok(WindowFrameBound::Preceding(n))
        } else {
            self.expect("FOLLOWING")?;
            Ok(WindowFrameBound::Following(n))
        }
    }
    fn exists(&mut self, negated: bool) -> Result<Expr> {
        self.expect("(")?;
        let subquery = Box::new(self.query()?);
        self.expect(")")?;
        Ok(Expr::Exists { subquery, negated })
    }
    pub(super) fn value(&mut self) -> Result<Option<ValueWithSpan>> {
        let Some(t) = self.peek() else {
            return Ok(None);
        };
        let span = self.locations[self.pos];
        if t.word("X")
            && self.tokens.get(self.pos + 1).is_some_and(|n| {
                n.kind == Kind::String && n.text.starts_with('\'') && n.span.start == t.span.end
            })
        {
            let next = self.tokens[self.pos + 1];
            self.pos += 2;
            return Ok(Some(ValueWithSpan {
                value: Value::HexStringLiteral(next.value()),
                span,
            }));
        }
        if t.text == ":"
            && self
                .tokens
                .get(self.pos + 1)
                .is_some_and(|n| n.kind == Kind::Word)
        {
            let next = self.tokens[self.pos + 1];
            self.pos += 2;
            return Ok(Some(ValueWithSpan {
                value: Value::Placeholder(format!(":{}", next.text)),
                span,
            }));
        }
        let value = match t.kind {
            Kind::Parameter => Value::Placeholder(t.text.to_owned()),
            Kind::Symbol if t.text == "?" => Value::Placeholder(t.text.to_owned()),
            Kind::String if t.text.starts_with('$') => {
                Value::DollarQuotedString(DollarQuotedString {
                    value: t.value(),
                    tag: t.text[1..]
                        .split('$')
                        .next()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                })
            }
            Kind::Number => Value::Number(t.text.to_owned(), false),
            Kind::String if t.text.starts_with('\'') => Value::SingleQuotedString(t.value()),
            Kind::Word if t.word("NULL") => Value::Null,
            Kind::Word if t.word("TRUE") || t.word("FALSE") => Value::Boolean(t.word("TRUE")),
            _ => return Ok(None),
        };
        let span = self.locations[self.pos];
        self.pos += 1;
        Ok(Some(ValueWithSpan { value, span }))
    }
    pub(super) fn ty(&mut self) -> Result<DataType> {
        let id = self.ident()?;
        Ok(match id.value.to_ascii_uppercase().as_str() {
            "UINT8" => DataType::UInt8,
            "UINT16" => DataType::UInt16,
            "UINT32" => DataType::UInt32,
            "UINT64" => DataType::UInt64,
            "INT16" => DataType::Int16,
            "INT32" => DataType::Int32,
            "INT64" => DataType::Int64,
            "INT2" => DataType::Int2(None),
            "INT4" => DataType::Int4(None),
            "INT8" => DataType::Int8(None),
            "UTINYINT" => DataType::UTinyInt,
            "USMALLINT" => DataType::USmallInt,
            "UBIGINT" => DataType::UBigInt,
            "FLOAT" => DataType::Float(ExactNumberInfo::None),
            "FLOAT32" => DataType::Float32,
            "FLOAT64" => DataType::Float64,
            "FLOAT4" => DataType::Float4,
            "FLOAT8" => DataType::Float8,
            "BLOB" => DataType::Blob(None),
            "BYTEA" => DataType::Bytea,
            "BINARY" => DataType::Binary(None),
            "VARBINARY" => DataType::Varbinary(None),
            "JSONB" => DataType::JSONB,
            "INTEGER" => DataType::Integer(None),
            "INT" => DataType::Int(None),
            "BIGINT" => DataType::BigInt(None),
            "SMALLINT" => DataType::SmallInt(None),
            "TINYINT" => DataType::TinyInt(None),
            "VARCHAR" => DataType::Varchar(None),
            "CHAR" => DataType::Char(None),
            "TEXT" => DataType::Text,
            "STRING" => DataType::String(None),
            "BOOLEAN" => DataType::Boolean,
            "BOOL" => DataType::Bool,
            "DATE" => DataType::Date,
            "TIMESTAMP" => DataType::Timestamp(None, TimezoneInfo::None),
            "REAL" => DataType::Real,
            "DOUBLE" if self.eat("PRECISION") => DataType::DoublePrecision,
            "DOUBLE" => DataType::Double(ExactNumberInfo::None),
            "JSON" => DataType::JSON,
            "DECIMAL" | "NUMERIC" | "DEC" => {
                let mut info = ExactNumberInfo::None;
                if self.eat("(") {
                    let p = self.integer()?;
                    info = if self.eat(",") {
                        ExactNumberInfo::PrecisionAndScale(
                            p,
                            self.integer()?
                                .try_into()
                                .map_err(|_| self.error("Decimal scale out of range"))?,
                        )
                    } else {
                        ExactNumberInfo::Precision(p)
                    };
                    self.expect(")")?;
                }
                match id.value.to_ascii_uppercase().as_str() {
                    "DECIMAL" => DataType::Decimal(info),
                    "DEC" => DataType::Dec(info),
                    _ => DataType::Numeric(info),
                }
            }
            _ => DataType::Custom(id.into(), vec![]),
        })
    }
    fn integer(&mut self) -> Result<u64> {
        let n = self
            .peek()
            .and_then(|t| t.text.parse().ok())
            .ok_or_else(|| self.error("Expected unsigned integer"))?;
        self.pos += 1;
        Ok(n)
    }
}

fn binary(t: &str) -> Option<(u8, BinaryOperator)> {
    use BinaryOperator as B;
    Some(match t {
        _ if t.eq_ignore_ascii_case("OR") => (1, B::Or),
        _ if t.eq_ignore_ascii_case("AND") => (2, B::And),
        "=" => (5, B::Eq),
        "<>" | "!=" => (5, B::NotEq),
        "<" => (5, B::Lt),
        "<=" => (5, B::LtEq),
        ">" => (5, B::Gt),
        ">=" => (5, B::GtEq),
        "~" => (5, B::PGRegexMatch),
        "~*" => (5, B::PGRegexIMatch),
        "!~" => (5, B::PGRegexNotMatch),
        "!~*" => (5, B::PGRegexNotIMatch),
        "|" => (6, B::BitwiseOr),
        "^" | "#" => (7, B::BitwiseXor),
        "&" => (8, B::BitwiseAnd),
        "<<" => (8, B::PGBitwiseShiftLeft),
        ">>" => (8, B::PGBitwiseShiftRight),
        "+" => (9, B::Plus),
        "-" => (9, B::Minus),
        "*" => (10, B::Multiply),
        "/" => (10, B::Divide),
        "%" => (10, B::Modulo),
        "||" => (10, B::StringConcat),
        "->" => (14, B::Arrow),
        "->>" => (14, B::LongArrow),
        _ => return None,
    })
}
