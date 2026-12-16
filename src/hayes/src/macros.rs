// Copyright 2026 The Android Open Source Project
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

//! Declarative macros for defining AT command enums and their parsers.

use nom::IResult;

use crate::types::Parsable;

/// A comma-separated AT command parameter.
///
/// Required parameters parse with [`Parsable`]. An `Option<T>` parameter is
/// `None` only when its slot is empty (end of input, or the next byte is `,`,
/// `;`, `\r`, or `\n`); a non-empty slot that fails to parse is an error.
pub trait CommandField<'a>: Sized {
    fn parse_field(input: &'a [u8]) -> IResult<&'a [u8], Self>;
}

impl<'a, T: Parsable<'a>> CommandField<'a> for T {
    fn parse_field(input: &'a [u8]) -> IResult<&'a [u8], Self> {
        T::parse(input)
    }
}

impl<'a, T: Parsable<'a>> CommandField<'a> for Option<T> {
    fn parse_field(input: &'a [u8]) -> IResult<&'a [u8], Self> {
        if matches!(input.first(), None | Some(b',' | b';' | b'\r' | b'\n')) {
            return Ok((input, None));
        }
        let (input, value) = T::parse(input)?;
        Ok((input, Some(value)))
    }
}

/// Parses the next parameter from `input` and consumes one trailing `,` if
/// present.
///
/// # Errors
///
/// Returns the `nom` error from [`CommandField::parse_field`].
pub fn next_field<'a, T: CommandField<'a>>(
    input: &mut &'a [u8],
) -> Result<T, nom::Err<nom::error::Error<&'a [u8]>>> {
    let (rest, value) = T::parse_field(input)?;
    *input = rest.strip_prefix(b",").unwrap_or(rest);
    Ok(value)
}

/// Defines an AT command enum and a `parse` function that tries each variant's
/// command prefix in declaration order and returns the first variant whose
/// prefix and parameters parse.
///
/// Each variant is written as `Variant => "PREFIX"`, `Variant(T, ...) =>
/// "PREFIX"`, or `Variant { field: T, ... } => "PREFIX"`. Parameters parse
/// left to right with [`CommandField`]. List longer prefixes before shorter
/// ones they start with (`"AT+COPS=?"` before `"AT+COPS="`).
macro_rules! at_commands {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident $(<$lt:lifetime>)? {
            $(
                $(#[$variant_meta:meta])*
                $variant:ident
                $(( $($tuple_ty:ty),+ $(,)? ))?
                $({ $($field:ident : $field_ty:ty),+ $(,)? })?
                => $prefix:literal
            ),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        $vis enum $name $(<$lt>)? {
            $(
                $(#[$variant_meta])*
                $variant
                $(( $($tuple_ty),+ ))?
                $({ $($field: $field_ty),+ })?,
            )+
        }

        impl $(<$lt>)? $name $(<$lt>)? {
            pub fn parse(input: &$($lt)? [u8]) -> nom::IResult<&$($lt)? [u8], Self> {
                $(
                    at_commands!(
                        @variant input, $prefix, $variant
                        $(( $($tuple_ty),+ ))?
                        $({ $($field: $field_ty),+ })?
                    );
                )+
                Err(nom::Err::Error(nom::error::Error::new(input, nom::error::ErrorKind::Alt)))
            }
        }
    };
    (@variant $input:ident, $prefix:literal, $variant:ident) => {
        if let Some(rest) = $input.strip_prefix($prefix.as_bytes()) {
            return Ok((rest, Self::$variant));
        }
    };
    (@variant $input:ident, $prefix:literal, $variant:ident ( $($ty:ty),+ )) => {
        'variant: {
            let Some(mut rest) = $input.strip_prefix($prefix.as_bytes()) else {
                break 'variant;
            };
            let value = Self::$variant($(
                match $crate::macros::next_field::<$ty>(&mut rest) {
                    Ok(value) => value,
                    Err(_) => break 'variant,
                },
            )+);
            return Ok((rest, value));
        }
    };
    (@variant $input:ident, $prefix:literal, $variant:ident { $($field:ident : $ty:ty),+ }) => {
        'variant: {
            let Some(mut rest) = $input.strip_prefix($prefix.as_bytes()) else {
                break 'variant;
            };
            let value = Self::$variant {$(
                $field: match $crate::macros::next_field::<$ty>(&mut rest) {
                    Ok(value) => value,
                    Err(_) => break 'variant,
                },
            )+};
            return Ok((rest, value));
        }
    };
}

#[cfg(test)]
mod tests {
    use crate::parser::QuotedString;

    at_commands! {
        #[derive(Debug, PartialEq)]
        enum TestCommand<'a> {
            Query => "AT+T?",
            QuerySupported => "AT+T=?",
            Set { mode: u8, name: Option<QuotedString<'a>>, act: Option<u8> } => "AT+T=",
            Pair(u8, Option<u8>) => "AT+P=",
            PairFallback => "AT+P=",
        }
    }

    at_commands! {
        #[derive(Debug, PartialEq)]
        enum NoLifetimeCommand {
            Answer => "ATA",
            LongPrefix => "AT+AB",
            ShortPrefix => "AT+A",
            Volume(u8) => "ATL",
        }
    }

    #[test]
    fn parses_first_matching_prefix_in_declaration_order() {
        assert_eq!(
            NoLifetimeCommand::parse(b"AT+AB"),
            Ok((&b""[..], NoLifetimeCommand::LongPrefix))
        );
        assert_eq!(
            NoLifetimeCommand::parse(b"AT+AX"),
            Ok((&b"X"[..], NoLifetimeCommand::ShortPrefix))
        );
        assert_eq!(TestCommand::parse(b"AT+T=?"), Ok((&b""[..], TestCommand::QuerySupported)));
    }

    #[test]
    fn unit_variant_leaves_trailing_input() {
        assert_eq!(NoLifetimeCommand::parse(b"ATA;X"), Ok((&b";X"[..], NoLifetimeCommand::Answer)));
    }

    #[test]
    fn struct_variant_fills_optional_slots() {
        assert_eq!(
            TestCommand::parse(b"AT+T=1,\"op\",7"),
            Ok((
                &b""[..],
                TestCommand::Set { mode: 1, name: Some(QuotedString("op")), act: Some(7) }
            ))
        );
        assert_eq!(
            TestCommand::parse(b"AT+T=1,,7"),
            Ok((&b""[..], TestCommand::Set { mode: 1, name: None, act: Some(7) }))
        );
        assert_eq!(
            TestCommand::parse(b"AT+T=1"),
            Ok((&b""[..], TestCommand::Set { mode: 1, name: None, act: None }))
        );
    }

    #[test]
    fn tuple_variant_parses_and_stops_at_terminator() {
        assert_eq!(
            TestCommand::parse(b"AT+P=3,4\r"),
            Ok((&b"\r"[..], TestCommand::Pair(3, Some(4))))
        );
        assert_eq!(TestCommand::parse(b"AT+P=3;X"), Ok((&b";X"[..], TestCommand::Pair(3, None))));
        assert_eq!(TestCommand::parse(b"AT+P=3\n"), Ok((&b"\n"[..], TestCommand::Pair(3, None))));
        assert_eq!(NoLifetimeCommand::parse(b"ATL2"), Ok((&b""[..], NoLifetimeCommand::Volume(2))));
    }

    #[test]
    fn invalid_parameter_falls_through_to_next_variant() {
        assert_eq!(TestCommand::parse(b"AT+P=x"), Ok((&b"x"[..], TestCommand::PairFallback)));
        assert_eq!(TestCommand::parse(b"AT+P=3,x"), Ok((&b"3,x"[..], TestCommand::PairFallback)));
    }

    #[test]
    fn unknown_command_is_an_error() {
        let unknown = b"AT+Q?".as_slice();
        assert_eq!(
            TestCommand::parse(unknown),
            Err(nom::Err::Error(nom::error::Error::new(unknown, nom::error::ErrorKind::Alt)))
        );
        let missing_arg = b"ATL".as_slice();
        assert_eq!(
            NoLifetimeCommand::parse(missing_arg),
            Err(nom::Err::Error(nom::error::Error::new(missing_arg, nom::error::ErrorKind::Alt)))
        );
    }
}
