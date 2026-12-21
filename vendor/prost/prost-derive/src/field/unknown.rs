use anyhow::{bail, Error};
use proc_macro2::TokenStream;
use quote::quote;
use syn::{Meta, Path};

use crate::field::{set_bool, word_attr};

#[derive(Clone)]
pub struct Field {}

impl Field {
    pub fn new(attrs: &[Meta]) -> Result<Option<Field>, Error> {
        let mut unknown = false;
        let mut unknown_attrs = Vec::new();

        for attr in attrs {
            if word_attr("unknown_fields", attr) {
                set_bool(&mut unknown, "duplicate unknown_fields attribute")?;
            } else {
                unknown_attrs.push(attr);
            }
        }

        if !unknown {
            return Ok(None);
        }

        match unknown_attrs.len() {
            0 => (),
            1 => bail!(
                "unknown attribute for unknown field set: {:?}",
                unknown_attrs[0]
            ),
            _ => bail!(
                "unknown attributes for unknown field set: {:?}",
                unknown_attrs
            ),
        }

        Ok(Some(Field {}))
    }

    pub fn encode(&self, prost_path: &Path, ident: TokenStream) -> TokenStream {
        quote! {
            #prost_path::Message::encode_raw(&#ident, buf)
        }
    }

    pub fn merge(&self, prost_path: &Path, ident: TokenStream) -> TokenStream {
        quote! {
            #prost_path::Message::merge_field(#ident, tag, wire_type, buf, ctx)
        }
    }

    pub fn encoded_len(&self, prost_path: &Path, ident: TokenStream) -> TokenStream {
        quote! {
            #prost_path::Message::encoded_len(&#ident)
        }
    }

    pub fn clear(&self, prost_path: &Path, ident: TokenStream) -> TokenStream {
        quote! {
            #prost_path::Message::clear(&mut #ident)
        }
    }
}
