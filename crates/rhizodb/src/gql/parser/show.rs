use super::ParseResult;
use super::Parser;
use crate::gql::ast::Clause;
use crate::gql::ast::ConstraintListing;
use crate::gql::ast::Expr;
use crate::gql::ast::FunctionListing;
use crate::gql::ast::IndexListing;
use crate::gql::ast::Listing;
use crate::gql::ast::Projection;
use crate::gql::ast::ProjectionItem;
use crate::gql::ast::ProjectionItems;
use crate::gql::ast::Show;
use crate::gql::ast::ShowColumns;
use crate::gql::ast::Span;
use crate::gql::ast::With;
use crate::gql::lexer::Punct;

const INDEX_LISTINGS: [(&str, IndexListing); 7] = [
    ("ALL", IndexListing::All),
    ("RANGE", IndexListing::Range),
    ("FULLTEXT", IndexListing::Fulltext),
    ("VECTOR", IndexListing::Vector),
    ("TEXT", IndexListing::Absent),
    ("POINT", IndexListing::Absent),
    ("LOOKUP", IndexListing::Absent),
];

impl Parser {
    pub(super) fn at_show_command(&self) -> bool {
        self.depth == 0 && self.at_keyword("SHOW")
    }

    pub(super) fn show_clauses(&mut self, clauses: &mut Vec<Clause>) -> ParseResult<bool> {
        self.expect_keyword("SHOW")?;
        let listing = self.listing()?;
        let columns = if !self.eat_keyword("YIELD") {
            ShowColumns::Default
        } else if self.eat_punct(Punct::Star) {
            ShowColumns::All
        } else {
            ShowColumns::Items(self.comma_separated(Self::yield_item)?)
        };
        if columns == ShowColumns::Default {
            let filter = self.where_filter()?;
            clauses.push(Clause::Show(Box::new(Show {
                listing,
                columns,
                filter,
            })));
            return Ok(false);
        }
        let (order_by, skip, limit) = self.paging()?;
        let filter = self.where_filter()?;
        if order_by.is_empty() && skip.is_none() && limit.is_none() {
            clauses.push(Clause::Show(Box::new(Show {
                listing,
                columns,
                filter,
            })));
            return Ok(true);
        }
        let names: Vec<_> = listing
            .shown(&columns)
            .into_iter()
            .map(|item| item.alias.unwrap_or(item.output))
            .collect();
        let items = || {
            ProjectionItems::Items(
                names
                    .iter()
                    .map(|name| ProjectionItem {
                        expr: Expr::Variable(name.clone()),
                        alias: Some(name.clone()),
                        span: Span { start: 0, end: 0 },
                    })
                    .collect(),
            )
        };
        clauses.push(Clause::Show(Box::new(Show {
            listing,
            columns,
            filter: None,
        })));
        clauses.push(Clause::With(With {
            projection: Projection {
                distinct: false,
                items: items(),
                order_by,
                skip,
                limit,
            },
            filter,
        }));
        if !self.at_clause_start() {
            clauses.push(Clause::Return(Projection {
                distinct: false,
                items: items(),
                order_by: Vec::new(),
                skip: None,
                limit: None,
            }));
        }
        Ok(true)
    }

    fn at_index_word(&self, ahead: usize) -> bool {
        self.keyword_at(ahead, "INDEX") || self.keyword_at(ahead, "INDEXES")
    }

    fn listing(&mut self) -> ParseResult<Listing> {
        if self.at_index_word(0) {
            self.pos += 1;
            return Ok(Listing::Indexes(IndexListing::All));
        }
        for (word, listing) in INDEX_LISTINGS {
            if self.at_keyword(word) && self.at_index_word(1) {
                self.pos += 2;
                return Ok(Listing::Indexes(listing));
            }
        }
        if let Some(listing) = self.routine_listing()? {
            return Ok(listing);
        }
        let listing = self.constraint_listing()?;
        if !self.eat_keyword("CONSTRAINT") {
            self.expect_keyword("CONSTRAINTS")?;
        }
        Ok(Listing::Constraints(listing))
    }

    fn at_function_word(&self, ahead: usize) -> bool {
        self.keyword_at(ahead, "FUNCTION") || self.keyword_at(ahead, "FUNCTIONS")
    }

    fn routine_listing(&mut self) -> ParseResult<Option<Listing>> {
        let (listing, words) = if self.keyword_at(0, "PROCEDURE")
            || self.keyword_at(0, "PROCEDURES")
        {
            (Listing::Procedures, 1)
        } else if self.at_function_word(0) {
            (Listing::Functions(FunctionListing::All), 1)
        } else if self.at_keyword("ALL") && self.at_function_word(1) {
            (Listing::Functions(FunctionListing::All), 2)
        } else if self.at_keyword("BUILT") && self.keyword_at(1, "IN") && self.at_function_word(2) {
            (Listing::Functions(FunctionListing::BuiltIn), 3)
        } else if self.at_keyword("USER")
            && self.keyword_at(1, "DEFINED")
            && self.at_function_word(2)
        {
            (Listing::Functions(FunctionListing::UserDefined), 3)
        } else {
            return Ok(None);
        };
        self.pos += words;
        if self.eat_keyword("EXECUTABLE") && self.eat_keyword("BY") {
            if self.at_keyword("CURRENT") && self.keyword_at(1, "USER") {
                self.pos += 2;
            } else {
                self.name()?;
            }
        }
        Ok(Some(listing))
    }

    fn constraint_listing(&mut self) -> ParseResult<ConstraintListing> {
        if self.eat_keyword("ALL") {
            return Ok(ConstraintListing::All);
        }
        let relationship = if self.eat_keyword("NODE") {
            Some(false)
        } else if self.eat_any_keyword(&["RELATIONSHIP", "REL"]) {
            Some(true)
        } else {
            None
        };
        let property = self.eat_keyword("PROPERTY");
        if self.eat_any_keyword(&["UNIQUE", "UNIQUENESS"]) {
            return Ok(ConstraintListing::Unique { relationship });
        }
        if !property && self.eat_keyword("KEY")
            || self.eat_any_keyword(&["EXIST", "EXISTENCE"])
            || property && self.eat_keyword("TYPE")
        {
            return Ok(ConstraintListing::Absent);
        }
        if relationship.is_none() && !property {
            return Ok(ConstraintListing::All);
        }
        Err(self.unexpected())
    }
}
