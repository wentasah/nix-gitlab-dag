//! Minimal parser of Nix `.drv` files (ATerm format).
//!
//! Only the input derivations are extracted. A derivation looks like
//!
//! ```text
//! Derive([outputs...],[("/nix/store/...-foo.drv",["out"]),...],[srcs...],"system",...)
//! ```
//!
//! With the `dynamic-derivations` experimental feature, the file starts
//! with `DrvWithVersion("xp-dyn-drv",` instead of `Derive(` and the
//! second element of each input tuple has a different shape. We only
//! need the first element (the path), so both variants are supported.

enum Term {
    Str(String),
    List(Vec<Term>),
    Tuple(Vec<Term>),
}

struct Parser<'a> {
    s: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn err<T>(&self, msg: &str) -> Result<T, String> {
        Err(format!("{msg} at byte {}", self.pos))
    }

    fn eat(&mut self, tok: &str) -> bool {
        if self.s[self.pos..].starts_with(tok.as_bytes()) {
            self.pos += tok.len();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, tok: &str) -> Result<(), String> {
        if self.eat(tok) {
            Ok(())
        } else {
            self.err(&format!("expected `{tok}`"))
        }
    }

    fn next(&mut self) -> Result<u8, String> {
        match self.s.get(self.pos) {
            Some(&c) => {
                self.pos += 1;
                Ok(c)
            }
            None => self.err("unexpected end of input"),
        }
    }

    fn string(&mut self) -> Result<String, String> {
        self.expect("\"")?;
        let mut out = Vec::new();
        loop {
            match self.next()? {
                b'"' => break,
                b'\\' => out.push(match self.next()? {
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    c => c,
                }),
                c => out.push(c),
            }
        }
        String::from_utf8(out).or_else(|_| self.err("invalid UTF-8 in string"))
    }

    fn seq(&mut self, close: u8) -> Result<Vec<Term>, String> {
        self.pos += 1; // opening bracket
        let mut items = Vec::new();
        if self.s.get(self.pos) == Some(&close) {
            self.pos += 1;
            return Ok(items);
        }
        loop {
            items.push(self.term()?);
            match self.next()? {
                b',' => continue,
                c if c == close => return Ok(items),
                _ => return self.err("expected `,` or closing bracket"),
            }
        }
    }

    fn term(&mut self) -> Result<Term, String> {
        match self.s.get(self.pos) {
            Some(b'"') => self.string().map(Term::Str),
            Some(b'[') => self.seq(b']').map(Term::List),
            Some(b'(') => self.seq(b')').map(Term::Tuple),
            _ => self.err("expected string, list or tuple"),
        }
    }
}

/// Returns the store paths of input derivations of the given derivation.
pub fn input_drvs(text: &str) -> Result<Vec<String>, String> {
    let mut p = Parser {
        s: text.as_bytes(),
        pos: 0,
    };
    if p.eat("DrvWithVersion(") {
        p.string()?;
        p.expect(",")?;
    } else {
        p.expect("Derive(")?;
    }
    p.term()?; // outputs
    p.expect(",")?;
    let Term::List(inputs) = p.term()? else {
        return p.err("inputDrvs is not a list");
    };
    inputs
        .into_iter()
        .map(|t| match t {
            Term::Tuple(mut v) if !v.is_empty() => match v.swap_remove(0) {
                Term::Str(path) => Ok(path),
                _ => p.err("input derivation path is not a string"),
            },
            _ => p.err("inputDrvs element is not a tuple"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic() {
        let drv = r#"Derive([("out","/nix/store/aaa-x","","")],[("/nix/store/bbb-y.drv",["out"]),("/nix/store/ccc-z.drv",["dev","out"])],["/nix/store/ddd-src"],"x86_64-linux","/bin/sh",["-c","echo \"hi\\\n\""],[("name","x")])"#;
        assert_eq!(
            input_drvs(drv).unwrap(),
            ["/nix/store/bbb-y.drv", "/nix/store/ccc-z.drv"]
        );
    }

    #[test]
    fn no_inputs() {
        let drv = r#"Derive([("out","/nix/store/aaa-x","","")],[],[],"builtin","builtin:fetchurl",[],[])"#;
        assert!(input_drvs(drv).unwrap().is_empty());
    }

    #[test]
    fn dynamic_derivations() {
        let drv = r#"DrvWithVersion("xp-dyn-drv",[("out","","r:sha256","")],[("/nix/store/bbb-y.drv",(["out"],[("out",["bin"])]))],[],"x86_64-linux","/bin/sh",[],[])"#;
        assert_eq!(input_drvs(drv).unwrap(), ["/nix/store/bbb-y.drv"]);
    }

    #[test]
    fn garbage() {
        assert!(input_drvs("foo").is_err());
        assert!(input_drvs("Derive([").is_err());
    }
}
