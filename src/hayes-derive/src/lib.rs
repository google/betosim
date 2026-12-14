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

#![deny(unsafe_code)]

use proc_macro::TokenStream;
use quote::quote;
use syn::{Data, DeriveInput, Fields, Ident, Type, parse_macro_input};

#[proc_macro_derive(ParsableEnum)]
pub fn parsable_enum_derive(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand_parsable_enum(&input).unwrap_or_else(syn::Error::into_compile_error).into()
}

fn expand_parsable_enum(input: &DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let Data::Enum(data) = &input.data else {
        return Err(syn::Error::new_spanned(
            name,
            "#[derive(ParsableEnum)] is only supported for enums",
        ));
    };

    let mut match_arms = Vec::new();
    let mut next_discriminant = 0u8;

    for variant in &data.variants {
        let v_name = &variant.ident;
        let val: u8 =
            if let Some((_, syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Int(lit_int), .. }))) =
                &variant.discriminant
            {
                lit_int.base10_parse()?
            } else {
                next_discriminant
            };
        next_discriminant = val.wrapping_add(1);

        match_arms.push(quote! {
            #val => Ok((input, Self::#v_name)),
        });
    }

    Ok(quote! {
        impl<'a> crate::types::Parsable<'a> for #name {
            fn parse(input: &'a [u8]) -> nom::IResult<&'a [u8], Self> {
                let (input, val) = <u8 as crate::types::Parsable>::parse(input)?;
                match val {
                    #(#match_arms)*
                    _ => Err(nom::Err::Error(nom::error::Error::new(input, nom::error::ErrorKind::MapRes))),
                }
            }
        }
    })
}

#[proc_macro_derive(CommandParser, attributes(command, parser))]
pub fn command_parser_derive(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand_command_parser(&input).unwrap_or_else(syn::Error::into_compile_error).into()
}

fn expand_command_parser(input: &DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let name = &input.ident;
    let has_lifetime = input.generics.lifetimes().next().is_some();
    let (generics, lt) =
        if has_lifetime { (quote!(<'a>), quote!('a)) } else { (quote!(), quote!()) };

    let Data::Enum(data) = &input.data else {
        return Err(syn::Error::new_spanned(
            name,
            "#[derive(CommandParser)] is only supported for enums",
        ));
    };

    let mut parser_fns = Vec::new();
    let mut parser_fn_names = Vec::new();
    for variant in &data.variants {
        let variant_name = &variant.ident;
        let parser_fn_name = Ident::new(
            &format!("parse_{}", variant_name.to_string().to_lowercase()),
            variant_name.span(),
        );

        let tag_attr =
            variant.attrs.iter().find(|a| a.path().is_ident("command")).ok_or_else(|| {
                syn::Error::new_spanned(
                    variant,
                    "All variants must have a #[command(tag = ...)] attribute",
                )
            })?;
        let syn::Meta::List(list) = &tag_attr.meta else {
            return Err(syn::Error::new_spanned(tag_attr, "command attribute must be a list"));
        };
        let nested = list.parse_args::<syn::MetaNameValue>()?;
        let syn::Expr::Lit(expr_lit) = nested.value else {
            return Err(syn::Error::new_spanned(
                &nested.value,
                "command attribute value must be a literal expression",
            ));
        };
        let syn::Lit::Str(lit_str) = expr_lit.lit else {
            return Err(syn::Error::new_spanned(
                &expr_lit.lit,
                "command attribute value must be a string literal",
            ));
        };
        let b = syn::LitByteStr::new(lit_str.value().as_bytes(), lit_str.span());
        let tag = quote! { #b };

        let (field_names, field_parsers) = match &variant.fields {
            Fields::Unnamed(fields) => {
                let (names, parsers): (Vec<_>, Vec<_>) = fields
                    .unnamed
                    .iter()
                    .enumerate()
                    .map(|(i, field)| {
                        let field_name = Ident::new(&format!("field_{i}"), variant_name.span());
                        Ok((quote! { #field_name }, generate_field_parser(&field_name, field)?))
                    })
                    .collect::<syn::Result<Vec<_>>>()?
                    .into_iter()
                    .unzip();
                (quote! { ( #(#names),* ) }, parsers)
            }
            Fields::Named(fields) => {
                let (names, parsers): (Vec<_>, Vec<_>) = fields
                    .named
                    .iter()
                    .map(|field| {
                        let field_name = field.ident.as_ref().ok_or_else(|| {
                            syn::Error::new_spanned(field, "Named field must have an identifier")
                        })?;
                        Ok((quote! { #field_name }, generate_field_parser(field_name, field)?))
                    })
                    .collect::<syn::Result<Vec<_>>>()?
                    .into_iter()
                    .unzip();
                (quote! { { #(#names),* } }, parsers)
            }
            Fields::Unit => (quote! {}, vec![]),
        };

        parser_fns.push(quote! {
            fn #parser_fn_name(input: &#lt [u8]) -> nom::IResult<&#lt [u8], Self> {
                let (input, _) = nom::bytes::complete::tag(#tag)(input)?;
                #(#field_parsers)*
                Ok((input, #name::#variant_name #field_names))
            }
        });
        parser_fn_names.push(parser_fn_name);
    }

    Ok(quote! {
        impl #generics #name #generics {
            #(#parser_fns)*

            pub fn parse(input: &#lt [u8]) -> nom::IResult<&#lt [u8], Self> {
                #(
                    if let Ok(result) = Self::#parser_fn_names(input) {
                        return Ok(result);
                    }
                )*
                Err(nom::Err::Error(nom::error::Error::new(input, nom::error::ErrorKind::Alt)))
            }
        }
    })
}

fn generate_field_parser(
    field_name: &Ident,
    field: &syn::Field,
) -> syn::Result<proc_macro2::TokenStream> {
    let field_type = &field.ty;

    let parse_field =
        if let Some(parser_attr) = field.attrs.iter().find(|a| a.path().is_ident("parser")) {
            let parser: syn::Expr = parser_attr.parse_args()?;
            quote! { let (input, #field_name) = #parser(input)?; }
        } else if let Some(inner_ty) = get_option_inner_type(field_type) {
            // Slot-aligned parsing: an optional field is None only when its comma- or
            // semicolon-delimited slot is empty. Non-empty tokens that fail to
            // parse trigger a syntax error.
            quote! {
                let (input, #field_name) = if input.is_empty()
                    || input.starts_with(b",")
                    || input.starts_with(b"\r")
                    || input.starts_with(b"\n")
                    || input.starts_with(b";")
                {
                    (input, None)
                } else {
                    let (input, v) = <#inner_ty as Parsable>::parse(input)?;
                    (input, Some(v))
                };
            }
        } else {
            quote! {
                let (input, #field_name) = <#field_type as Parsable>::parse(input)?;
            }
        };

    Ok(quote! {
        #parse_field
        let (input, _) = nom::combinator::opt(nom::bytes::complete::tag(b","))(input)?;
    })
}

fn get_option_inner_type(ty: &Type) -> Option<&Type> {
    let Type::Path(type_path) = ty else { return None };
    let mut segments = type_path.path.segments.iter();
    let (Some(seg), None) = (segments.next(), segments.next()) else {
        return None;
    };
    if seg.ident != "Option" {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &seg.arguments else { return None };
    let mut generic_args = args.args.iter();
    let (Some(syn::GenericArgument::Type(inner_ty)), None) =
        (generic_args.next(), generic_args.next())
    else {
        return None;
    };
    Some(inner_ty)
}
