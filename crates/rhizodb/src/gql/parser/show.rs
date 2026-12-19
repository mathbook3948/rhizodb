use super::ParseResult;
use super::Parser;
use crate::gql::ast::Clause;
use crate::gql::ast::ConstraintListing;
use crate::gql::ast::IndexListing;
use crate::gql::ast::Listing;
use crate::gql::ast::Query;
use crate::gql::ast::Show;
use crate::gql::ast::ShowColumns;
use crate::gql::ast::SingleQuery;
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
        self.at_keyword("SHOW")
    }

    pub(super) fn show_query(&mut self) -> ParseResult<Query> {
        self.expect_keyword("SHOW")?;
        let listing = self.listing()?;
        let columns = if !self.eat_keyword("YIELD") {
            ShowColumns::Default
        } else if self.eat_punct(Punct::Star) {
            ShowColumns::All
        } else {
            ShowColumns::Items(self.comma_separated(Self::yield_item)?)
        };
        let filter = self.where_filter()?;
        let yielded = columns != ShowColumns::Default;
        let mut clauses = vec![Clause::Show(Box::new(Show {
            listing,
            columns,
            filter,
        }))];
        while yielded && self.at_clause_start() {
            clauses.push(self.clause()?);
        }
        Ok(Query::Single(SingleQuery { clauses }))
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
        let listing = self.constraint_listing()?;
        if !self.eat_keyword("CONSTRAINT") {
            self.expect_keyword("CONSTRAINTS")?;
        }
        Ok(Listing::Constraints(listing))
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
