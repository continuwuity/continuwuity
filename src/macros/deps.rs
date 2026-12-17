use proc_macro2::TokenStream;
use quote::quote;
use syn::{
	Data, DeriveInput, Error, Fields, GenericArgument, PathArguments, Type, spanned::Spanned,
};

use crate::Result;

/// How a field in a `#[derive(FromDeps)]` struct should be initialized.
enum FieldMode {
	Auto,
	Default,
	Nested,
	Map(Option<String>),
}

/// Returns `true` if `ty` is syntactically `Arc<Map>` (or
/// `...::Arc<...::Map>`).
fn is_arc_map(ty: &Type) -> bool {
	let Type::Path(type_path) = ty else {
		return false;
	};
	if type_path.qself.is_some() {
		return false;
	}
	let Some(last_seg) = type_path.path.segments.last() else {
		return false;
	};
	if last_seg.ident != "Arc" {
		return false;
	}
	let PathArguments::AngleBracketed(args) = &last_seg.arguments else {
		return false;
	};
	if args.args.len() != 1 {
		return false;
	}
	let Some(GenericArgument::Type(Type::Path(inner))) = args.args.first() else {
		return false;
	};
	if inner.qself.is_some() {
		return false;
	}
	inner
		.path
		.segments
		.last()
		.is_some_and(|seg| seg.ident == "Map")
}

/// Generates `impl crate::service::FromDeps` for a struct with named fields.
pub(crate) fn derive(input: &DeriveInput) -> Result<TokenStream> {
	let ident = &input.ident;
	let Data::Struct(data) = &input.data else {
		return Err(Error::new(input.span(), "FromDeps can only be derived for structs"));
	};
	let Fields::Named(fields) = &data.fields else {
		return Err(Error::new(
			data.fields.span(),
			"FromDeps requires a struct with named fields",
		));
	};

	let mut inits = Vec::with_capacity(fields.named.len());
	for field in &fields.named {
		let field_ident = field
			.ident
			.as_ref()
			.ok_or_else(|| Error::new(field.span(), "expected named field"))?;

		let mut mode = FieldMode::Auto;
		for attr in &field.attrs {
			if attr.path().is_ident("from_deps") {
				attr.parse_nested_meta(|meta| {
					if !matches!(mode, FieldMode::Auto) {
						return Err(meta.error("duplicate `from_deps` mode on field"));
					}
					if meta.path.is_ident("default") {
						mode = FieldMode::Default;
						Ok(())
					} else if meta.path.is_ident("nested") {
						mode = FieldMode::Nested;
						Ok(())
					} else if meta.path.is_ident("map") {
						let col = if meta.input.peek(syn::Token![=]) {
							let lit: syn::LitStr = meta.value()?.parse()?;
							Some(lit.value())
						} else {
							None
						};
						mode = FieldMode::Map(col);
						Ok(())
					} else {
						Err(meta.error("expected `default`, `nested`, or `map`"))
					}
				})?;
			}
		}

		let init = match mode {
			| FieldMode::Default => quote! { #field_ident: ::std::default::Default::default() },
			| FieldMode::Nested => {
				quote! { #field_ident: crate::service::FromDeps::from_deps(ctx) }
			},
			| FieldMode::Map(Some(col)) => quote! { #field_ident: ctx.map(#col) },
			| FieldMode::Map(None) => quote! { #field_ident: ctx.map(stringify!(#field_ident)) },
			| FieldMode::Auto if is_arc_map(&field.ty) => {
				quote! { #field_ident: ctx.map(stringify!(#field_ident)) }
			},
			| FieldMode::Auto => quote! { #field_ident: ctx.get() },
		};
		inits.push(init);
	}

	Ok(quote! {
		impl crate::service::FromDeps for #ident {
			fn from_deps(ctx: &crate::service::BuildCtx) -> Self {
				Self {
					#(#inits,)*
				}
			}
		}
	})
}
