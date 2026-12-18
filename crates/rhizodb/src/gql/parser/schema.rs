use super::ParseResult;
use super::Parser;
use crate::gql::ast::CreateIndex;
use crate::gql::ast::Expr;
use crate::gql::ast::Literal;
use crate::gql::ast::Name;
use crate::gql::ast::Schema;
use crate::gql::ast::SchemaIndex;
use crate::gql::lexer::Punct;
use crate::gql::lexer::TokenKind;

const INDEX_KINDS: [&str; 6] = ["RANGE", "FULLTEXT", "VECTOR", "TEXT", "POINT", "LOOKUP"];

const UNSUPPORTED_INDEX_KINDS: [&str; 3] = ["TEXT", "POINT", "LOOKUP"];

impl Parser {
    pub(super) fn at_schema_command(&self) -> bool {
        let index_or_constraint =
            |ahead| self.keyword_at(ahead, "INDEX") || self.keyword_at(ahead, "CONSTRAINT");
        self.at_keyword("CREATE")
            && !self.punct_at(2, Punct::Eq)
            && (index_or_constraint(1) || INDEX_KINDS.iter().any(|kind| self.keyword_at(1, kind)))
            || self.at_keyword("DROP") && index_or_constraint(1)
    }

    pub(super) fn schema_command(&mut self) -> ParseResult<Schema> {
        if self.eat_keyword("DROP") {
            let constraint = self.eat_keyword("CONSTRAINT");
            if !constraint {
                self.expect_keyword("INDEX")?;
            }
            let name = self.schema_name()?;
            let if_exists = self.eat_keyword("IF");
            if if_exists {
                self.expect_keyword("EXISTS")?;
            }
            return Ok(Schema::Drop {
                name,
                constraint,
                if_exists,
            });
        }
        self.expect_keyword("CREATE")?;
        if self.eat_keyword("CONSTRAINT") {
            return self.create_constraint().map(Schema::Create);
        }
        if UNSUPPORTED_INDEX_KINDS
            .iter()
            .any(|kind| self.at_keyword(kind))
        {
            return Err(self.unsupported());
        }
        let kind = if self.eat_keyword("FULLTEXT") {
            SchemaIndex::Keyword
        } else if self.eat_keyword("VECTOR") {
            SchemaIndex::Vector
        } else {
            self.eat_keyword("RANGE");
            SchemaIndex::Property
        };
        self.expect_keyword("INDEX")?;
        let (name, if_not_exists) = self.schema_head()?;
        let (variable, relationship, target) = self.schema_pattern()?;
        self.expect_keyword("ON")?;
        let properties = match kind {
            SchemaIndex::Keyword => {
                self.expect_keyword("EACH")?;
                self.expect_punct(Punct::LBracket)?;
                let properties =
                    self.comma_separated(|parser| parser.schema_property(&variable))?;
                self.expect_punct(Punct::RBracket)?;
                properties
            }
            SchemaIndex::Vector => vec![self.single_property(&variable, false)?],
            _ => vec![self.single_property(&variable, true)?],
        };
        let options = if self.eat_keyword("OPTIONS") {
            Some(self.nested(Self::expression)?)
        } else {
            None
        };
        Ok(Schema::Create(CreateIndex {
            name,
            if_not_exists,
            kind,
            relationship,
            target,
            properties,
            options,
        }))
    }

    fn create_constraint(&mut self) -> ParseResult<CreateIndex> {
        let (name, if_not_exists) = self.schema_head()?;
        let (variable, relationship, target) = self.schema_pattern()?;
        self.expect_keyword("REQUIRE")?;
        let property = self.single_property(&variable, false)?;
        self.expect_keyword("IS")?;
        let element: &[&str] = if relationship {
            &["RELATIONSHIP", "REL"]
        } else {
            &["NODE"]
        };
        self.eat_any_keyword(element);
        if !self.eat_keyword("UNIQUE") {
            let other_element = ["NODE", "RELATIONSHIP", "REL"]
                .iter()
                .any(|word| self.at_keyword(word) && !element.contains(word));
            return Err(if other_element {
                self.unexpected()
            } else {
                self.unsupported()
            });
        }
        let options = if self.eat_keyword("OPTIONS") {
            Some(self.nested(Self::expression)?)
        } else {
            None
        };
        Ok(CreateIndex {
            name,
            if_not_exists,
            kind: SchemaIndex::Unique,
            relationship,
            target,
            properties: vec![property],
            options,
        })
    }

    fn schema_head(&mut self) -> ParseResult<(Expr, bool)> {
        let name = self.schema_name()?;
        let if_not_exists = self.eat_keyword("IF");
        if if_not_exists {
            self.expect_keyword("NOT")?;
            self.expect_keyword("EXISTS")?;
        }
        self.expect_keyword("FOR")?;
        Ok((name, if_not_exists))
    }

    fn schema_name(&mut self) -> ParseResult<Expr> {
        if self.at_keyword("FOR") || self.at_keyword("IF") && self.keyword_at(1, "NOT") {
            return Err(self.unsupported());
        }
        let name = match self.kind_at(0) {
            Some(TokenKind::Parameter(name)) => Expr::Parameter(Name::new(name.as_str())),
            Some(TokenKind::Word { text, quoted })
                if *quoted
                    || !["IF", "FOR", "ON"]
                        .iter()
                        .any(|word| text.eq_ignore_ascii_case(word)) =>
            {
                Expr::Literal(Literal::String(text.clone()))
            }
            _ => return Err(self.unexpected()),
        };
        self.pos += 1;
        Ok(name)
    }

    fn schema_pattern(&mut self) -> ParseResult<(Name, bool, Name)> {
        self.expect_punct(Punct::LParen)?;
        if self.eat_punct(Punct::RParen) {
            let incoming = self.eat_punct(Punct::Lt);
            self.expect_punct(Punct::Minus)?;
            self.expect_punct(Punct::LBracket)?;
            let (variable, target) = self.schema_element()?;
            self.expect_punct(Punct::RBracket)?;
            self.expect_punct(Punct::Minus)?;
            if !incoming {
                self.eat_punct(Punct::Gt);
            }
            self.expect_punct(Punct::LParen)?;
            self.expect_punct(Punct::RParen)?;
            return Ok((variable, true, target));
        }
        let (variable, target) = self.schema_element()?;
        self.expect_punct(Punct::RParen)?;
        Ok((variable, false, target))
    }

    fn schema_element(&mut self) -> ParseResult<(Name, Name)> {
        let variable = self.name()?;
        self.expect_punct(Punct::Colon)?;
        let target = self.name()?;
        if self.at_punct(Punct::Pipe)
            || self.at_punct(Punct::Colon)
            || self.at_punct(Punct::Ampersand)
        {
            return Err(self.unsupported());
        }
        Ok((variable, target))
    }

    fn single_property(&mut self, variable: &Name, parentheses_needed: bool) -> ParseResult<Name> {
        let opened = self.eat_punct(Punct::LParen);
        if parentheses_needed && !opened {
            return Err(self.unexpected());
        }
        let property = self.schema_property(variable)?;
        if opened {
            if self.at_punct(Punct::Comma) {
                return Err(self.unsupported());
            }
            self.expect_punct(Punct::RParen)?;
        }
        Ok(property)
    }

    fn schema_property(&mut self, variable: &Name) -> ParseResult<Name> {
        if self.name()? != *variable {
            self.pos -= 1;
            return Err(self.unexpected());
        }
        self.expect_punct(Punct::Dot)?;
        self.name()
    }
}
