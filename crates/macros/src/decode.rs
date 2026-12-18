//! `#[derive(Decode)]`: a configuration type read from a mapping's keys.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{Attribute, Data, DeriveInput, Fields, Ident, LitStr, Token, Type};

/// What a field's attributes, serde's or the decoder's own, say about reading it, and
/// what the decoder's own say about describing it.
#[derive(Default)]
struct FieldSpec {
    rename: Option<String>,
    default: Option<Option<syn::Path>>,
    flatten: bool,
    skip: bool,
    source: bool,
    with: Option<syn::Path>,
    label: Option<LitStr>,
    /// Of a tagged variant: its label in a word.
    short: Option<LitStr>,
    group: Option<LitStr>,
    key_label: Option<LitStr>,
    called: Option<LitStr>,
    applies: Option<syn::Expr>,
    left_out: Option<syn::Expr>,
    writing: Option<syn::Expr>,
}

#[derive(Default)]
struct ContainerSpec {
    default: bool,
    check: Option<syn::Path>,
    describe: Option<syn::Path>,
    bound: Option<syn::WhereClause>,
    tag: Option<String>,
    label: Option<LitStr>,
    snake_case: bool,
    transparent: bool,
}

fn skip_value(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<()> {
    if meta.input.peek(Token![=]) {
        meta.value()?.parse::<syn::Expr>()?;
    } else if meta.input.peek(syn::token::Paren) {
        meta.input.parse::<proc_macro2::TokenTree>()?;
    }
    Ok(())
}

fn attributes(attrs: &[Attribute]) -> impl Iterator<Item = &Attribute> {
    let read = |attr: &&Attribute| attr.path().is_ident("serde") || attr.path().is_ident("decode");
    attrs.iter().filter(read)
}

fn container(attrs: &[Attribute]) -> syn::Result<ContainerSpec> {
    let mut spec = ContainerSpec::default();
    for attr in attributes(attrs) {
        let own = attr.path().is_ident("decode");
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("default") && !meta.input.peek(Token![=]) {
                spec.default = true;
            } else if meta.path.is_ident("rename_all") {
                let rule = meta.value()?.parse::<LitStr>()?;
                if rule.value() != "snake_case" {
                    return Err(syn::Error::new_spanned(
                        rule,
                        "Decode spells only snake_case",
                    ));
                }
                spec.snake_case = true;
            } else if meta.path.is_ident("transparent") {
                spec.transparent = true;
            } else if meta.path.is_ident("tag") {
                spec.tag = Some(meta.value()?.parse::<LitStr>()?.value());
            } else if own && meta.path.is_ident("check") {
                spec.check = Some(meta.value()?.parse::<LitStr>()?.parse()?);
            } else if own && meta.path.is_ident("describe") {
                spec.describe = Some(meta.value()?.parse::<LitStr>()?.parse()?);
            } else if own && meta.path.is_ident("label") {
                spec.label = Some(meta.value()?.parse()?);
            } else if own && meta.path.is_ident("bound") {
                let bound = meta.value()?.parse::<LitStr>()?.value();
                spec.bound = Some(syn::parse_str(&format!("where {bound}"))?);
            } else if own {
                return Err(meta.error("unknown decode attribute"));
            } else {
                skip_value(&meta)?;
            }
            Ok(())
        })?;
    }
    Ok(spec)
}

fn field_spec(attrs: &[Attribute]) -> syn::Result<FieldSpec> {
    let mut spec = FieldSpec::default();
    for attr in attributes(attrs) {
        let own = attr.path().is_ident("decode");
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") {
                spec.rename = Some(meta.value()?.parse::<LitStr>()?.value());
            } else if meta.path.is_ident("default") {
                spec.default = Some(match meta.input.peek(Token![=]) {
                    true => Some(meta.value()?.parse::<LitStr>()?.parse()?),
                    false => None,
                });
            } else if meta.path.is_ident("flatten") {
                spec.flatten = true;
            } else if meta.path.is_ident("skip") || meta.path.is_ident("skip_deserializing") {
                spec.skip = true;
            } else if own && meta.path.is_ident("source") {
                spec.source = true;
            } else if own && meta.path.is_ident("with") {
                spec.with = Some(meta.value()?.parse::<LitStr>()?.parse()?);
            } else if own && meta.path.is_ident("label") {
                spec.label = Some(meta.value()?.parse()?);
            } else if own && meta.path.is_ident("short") {
                spec.short = Some(meta.value()?.parse()?);
            } else if own && meta.path.is_ident("group") {
                spec.group = Some(meta.value()?.parse()?);
            } else if own && meta.path.is_ident("key_label") {
                spec.key_label = Some(meta.value()?.parse()?);
            } else if own && meta.path.is_ident("called") {
                spec.called = Some(meta.value()?.parse()?);
            } else if own && meta.path.is_ident("applies") {
                spec.applies = Some(meta.value()?.parse()?);
            } else if own && meta.path.is_ident("writing") {
                spec.writing = Some(meta.value()?.parse()?);
            } else if own && meta.path.is_ident("left_out") {
                spec.left_out = Some(meta.value()?.parse()?);
            } else if own {
                return Err(meta.error("unknown decode attribute"));
            } else {
                skip_value(&meta)?;
            }
            Ok(())
        })?;
    }
    Ok(spec)
}

/// The keys, the decoding and the description of a set of named fields, read from `map`.
struct Read {
    keys: TokenStream,
    /// Adds the keys whose values are named entries.
    names: TokenStream,
    lets: TokenStream,
    build: TokenStream,
    /// Adds each field's description to `record`.
    describe: TokenStream,
}

/// `text` as an `Option<String>`.
fn text(text: Option<&LitStr>) -> TokenStream {
    match text {
        Some(text) => quote!(::std::option::Option::Some(::std::string::String::from(#text))),
        None => quote!(::std::option::Option::None),
    }
}

fn named(fields: &syn::FieldsNamed, defaults: bool) -> syn::Result<Read> {
    let base = quote!(::skyhook_base::decode);
    let (mut keys, mut names, mut lets, mut build, mut describe) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (index, field) in fields.named.iter().enumerate() {
        let ident = field.ident.as_ref().expect("named field");
        let ty: &Type = &field.ty;
        let spec = field_spec(&field.attrs)?;
        let var = format_ident!("__field{index}");
        let key = spec
            .rename
            .clone()
            .unwrap_or_else(|| ident.to_string().trim_start_matches("r#").to_owned());
        if spec.short.is_some() {
            return Err(syn::Error::new_spanned(
                field,
                "short names a tagged variant",
            ));
        }
        let own = spec.label.is_some()
            || spec.key_label.is_some()
            || spec.called.is_some()
            || spec.applies.is_some()
            || spec.left_out.is_some()
            || spec.writing.is_some();
        let unread = spec.source || spec.skip;
        if ((unread || spec.flatten) && own) || (unread && spec.group.is_some()) {
            return Err(syn::Error::new_spanned(
                field,
                "a label, key_label, applies or left_out describes a field read by its own key, and a \
                 group one that is read",
            ));
        }
        let read = if spec.source {
            quote!(::std::option::Option::Some(node.at.clone()))
        } else if spec.skip {
            quote!(::std::option::Option::Some(
                ::std::default::Default::default()
            ))
        } else if spec.flatten {
            keys.push(quote!(<#ty as #base::Fields>::keys(map, keys);));
            names.push(quote!(<#ty as #base::Fields>::named(names);));
            let group = match &spec.group {
                Some(group) => quote!(::std::option::Option::Some(#group)),
                None => quote!(::std::option::Option::None),
            };
            describe.push(quote! {
                let mut inner = #base::Record::default();
                <#ty as #base::Fields>::describe_fields(reach, &mut inner);
                record.append(inner, #group);
            });
            quote!(<#ty as #base::Fields>::decode_fields(node, map, cx, missing))
        } else {
            keys.push(quote!(keys.push(#key);));
            names.push(quote!(if <#ty as #base::Decode>::NAMED { names.push(#key); }));
            let field = match &spec.with {
                Some(with) => quote!(#base::field_with::<#ty>(map, #key, cx, missing, #with)),
                None => quote!(#base::field::<#ty>(map, #key, cx, missing)),
            };
            let absent = match (&spec.default, defaults) {
                (Some(Some(path)), _) => Some(quote!(#path())),
                (Some(None), _) => Some(quote!(<#ty as ::std::default::Default>::default())),
                (None, true) => Some(quote!(__defaults.#ident)),
                (None, false) => None,
            };
            let left_out = match (&spec.left_out, &absent) {
                (Some(left_out), _) => quote!(#left_out),
                (None, Some(absent)) => quote!(#base::LeftOut::taking(&#absent)),
                (None, None) => quote!(#base::LeftOut::absent::<#ty>()),
            };
            let shape = match &spec.key_label {
                Some(names) => quote!(<#ty as #base::Decode>::describe(reach).keyed(#names)),
                None => quote!(<#ty as #base::Decode>::describe(reach)),
            };
            let shape = match &spec.called {
                Some(called) => quote!(#shape.called(#called)),
                None => shape,
            };
            let applies = match &spec.applies {
                Some(applies) => {
                    quote!(::std::option::Option::Some(#base::Applies::from(#applies)))
                }
                None => quote!(::std::option::Option::None),
            };
            let (label, group) = (text(spec.label.as_ref()), text(spec.group.as_ref()));
            let writing = match &spec.writing {
                Some(writing) => quote!(#base::Writing::#writing),
                None => quote!(#base::Writing::Machine),
            };
            describe.push(quote! {
                record.fields.push(#base::Field {
                    key: ::std::string::String::from(#key),
                    label: #label,
                    group: #group,
                    left_out: #left_out,
                    null: <#ty as #base::Decode>::NULL == #base::Null::Distinct,
                    applies: #applies,
                    shape: #shape,
                    text: #writing,
                });
            });
            match absent {
                Some(absent) => quote! {
                    match map.contains(#key) {
                        true => #field.or_else(|| ::std::option::Option::Some(#absent)),
                        false => ::std::option::Option::Some(#absent),
                    }
                },
                None => field,
            }
        };
        lets.push(quote!(let #var: ::std::option::Option<#ty> = #read;));
        build.push(quote!(#ident: #var?));
    }
    Ok(Read {
        keys: quote!(#(#keys)*),
        names: quote!(#(#names)*),
        lets: quote!(#(#lets)*),
        build: quote!(#(#build),*),
        describe: quote!(#({ #describe })*),
    })
}

pub(crate) fn derive(input: &DeriveInput) -> syn::Result<TokenStream> {
    let base = quote!(::skyhook_base::decode);
    let spec = container(&input.attrs)?;
    let name = &input.ident;
    let (generics, types, _) = input.generics.split_for_impl();
    let bound = &spec.bound;
    if spec.transparent {
        let fields = match &input.data {
            Data::Struct(data) => Vec::from_iter(&data.fields),
            _ => Vec::new(),
        };
        let [field] = fields[..] else {
            return Err(syn::Error::new_spanned(
                name,
                "transparent Decode reads one field",
            ));
        };
        let ty = &field.ty;
        let build = match &field.ident {
            Some(ident) => quote!(Self { #ident: value }),
            None => quote!(Self(value)),
        };
        return Ok(quote! {
            impl #generics #base::Decode for #name #types #bound {
                fn decode(
                    node: &#base::Node,
                    cx: &mut #base::Context,
                ) -> ::std::option::Option<Self> {
                    <#ty as #base::Decode>::decode(node, cx).map(|value| #build)
                }

                const NAMED: bool = <#ty as #base::Decode>::NAMED;
                const NULL: #base::Null = <#ty as #base::Decode>::NULL;

                fn describe(reach: #base::Reach) -> #base::Shape {
                    <#ty as #base::Decode>::describe(reach)
                }
            }
        });
    }
    if spec.label.is_some() && !matches!(input.data, Data::Enum(_)) {
        return Err(syn::Error::new_spanned(
            name,
            "a container's label is its tag's",
        ));
    }
    let (keys, names, decode, describe) = match &input.data {
        Data::Struct(data) => {
            let Fields::Named(fields) = &data.fields else {
                return Err(syn::Error::new_spanned(name, "Decode reads named fields"));
            };
            let Read {
                keys,
                names,
                lets,
                build,
                describe,
            } = named(fields, spec.default)?;
            let defaults = spec
                .default
                .then(|| quote!(let __defaults = <Self as ::std::default::Default>::default();));
            (
                keys,
                quote!(fn named(names: &mut ::std::vec::Vec<&'static str>) { #names }),
                quote! {
                    #defaults
                    #lets
                    ::std::option::Option::Some(Self { #build })
                },
                quote! {
                    #defaults
                    #describe
                },
            )
        }
        Data::Enum(data) => {
            let Some(tag) = &spec.tag else {
                return Err(syn::Error::new_spanned(name, "Decode reads a tagged enum"));
            };
            let (mut names, mut variant_keys, mut arms, mut variants) =
                (Vec::new(), Vec::new(), Vec::new(), Vec::new());
            for variant in &data.variants {
                let ident: &Ident = &variant.ident;
                let variant_spec = field_spec(&variant.attrs)?;
                let spelled = variant_spec
                    .rename
                    .unwrap_or_else(|| match spec.snake_case {
                        true => crate::snake(&ident.to_string()),
                        false => ident.to_string(),
                    });
                let (keys, arm, describe) = match &variant.fields {
                    Fields::Unnamed(fields) if fields.unnamed.len() == 1 => {
                        let ty = &fields.unnamed[0].ty;
                        (
                            quote!(<#ty as #base::Fields>::keys(map, keys);),
                            quote! {
                                <#ty as #base::Fields>::decode_fields(node, map, cx, missing)
                                    .map(Self::#ident)
                            },
                            quote!(<#ty as #base::Fields>::describe_fields(reach, record);),
                        )
                    }
                    Fields::Named(fields) => {
                        let Read {
                            keys,
                            lets,
                            build,
                            describe,
                            ..
                        } = named(fields, false)?;
                        (
                            keys,
                            quote!({ #lets ::std::option::Option::Some(Self::#ident { #build }) }),
                            describe,
                        )
                    }
                    _ => {
                        return Err(syn::Error::new_spanned(
                            variant,
                            "Decode reads a tagged variant's fields or one flattened value",
                        ));
                    }
                };
                arms.push(quote!(#spelled => #arm,));
                variant_keys.push((spelled.clone(), keys));
                let label = text(variant_spec.label.as_ref());
                let short = text(variant_spec.short.as_ref());
                variants.push(quote! {
                    #base::Variant {
                        name: ::std::string::String::from(#spelled),
                        label: #label,
                        short: #short,
                        record: {
                            let mut own = #base::Record::default();
                            let record = &mut own;
                            #describe
                            own
                        },
                    }
                });
                names.push(spelled);
            }
            let label = text(spec.label.as_ref());
            let chosen = variant_keys
                .iter()
                .map(|(spelled, keys)| quote!(::std::option::Option::Some(#spelled) => { #keys }));
            let every = variant_keys.iter().map(|(_, keys)| keys);
            (
                quote! {
                    keys.push(#tag);
                    match map.get(#tag).and_then(#base::Node::as_str) {
                        #(#chosen)*
                        _ => { #(#every)* }
                    }
                },
                TokenStream::new(),
                quote! {
                    let ::std::option::Option::Some(tag) = map.get(#tag) else {
                        missing.push(#tag);
                        return ::std::option::Option::None;
                    };
                    let segment = || #base::Segment::Key(#tag.to_owned());
                    let ::std::option::Option::Some(variant) = tag.as_str() else {
                        cx.within(segment(), |cx| cx.expected(tag, "a string"));
                        return ::std::option::Option::None;
                    };
                    match variant {
                        #(#arms)*
                        other => {
                            let names = #base::one_of([#(#names),*]);
                            cx.within(segment(), |cx| cx.error(tag, ::std::format_args!(
                                "unknown variant `{other}`, expected one of {names}"
                            )));
                            ::std::option::Option::None
                        }
                    }
                },
                quote! {
                    let tag = #base::Tagged {
                        group: ::std::option::Option::None,
                        key: ::std::string::String::from(#tag),
                        label: #label,
                        variants: ::std::vec![#(#variants),*],
                    };
                    let tagged = #base::Record {
                        fields: ::std::vec::Vec::new(),
                        tag: ::std::option::Option::Some(tag),
                        ..::std::default::Default::default()
                    };
                    record.append(tagged, ::std::option::Option::None);
                },
            )
        }
        Data::Union(_) => return Err(syn::Error::new_spanned(name, "Decode reads no union")),
    };
    let checked = match &spec.check {
        Some(check) => quote! {
            let mut value = value?;
            if cx.refusals() == before {
                #check(&mut value, node, cx);
            }
            ::std::option::Option::Some(value)
        },
        None => quote!(value),
    };
    let describe = match &spec.describe {
        Some(described) => quote! {
            let mut own = #base::Record::default();
            {
                let record = &mut own;
                #describe
            }
            #described(&mut own);
            record.append(own, ::std::option::Option::None);
        },
        None => describe,
    };
    Ok(quote! {
        impl #generics #base::Fields for #name #types #bound {
            fn keys(map: &#base::Map, keys: &mut ::std::vec::Vec<&'static str>) {
                #keys
            }

            #names

            #[allow(unused_variables)]
            fn describe_fields(reach: #base::Reach, record: &mut #base::Record) {
                #describe
            }

            #[allow(unused_variables)]
            fn decode_fields(
                node: &#base::Node,
                map: &#base::Map,
                cx: &mut #base::Context,
                missing: &mut ::std::vec::Vec<&'static str>,
            ) -> ::std::option::Option<Self> {
                let before = cx.refusals();
                #[allow(unused_mut)]
                let mut read = || -> ::std::option::Option<Self> { #decode };
                let value = read();
                #checked
            }
        }

        impl #generics #base::Decode for #name #types #bound {
            fn decode(
                node: &#base::Node,
                cx: &mut #base::Context,
            ) -> ::std::option::Option<Self> {
                #base::decode_mapping::<Self>(node, cx)
            }

            fn describe(reach: #base::Reach) -> #base::Shape {
                let mut record = #base::Record::default();
                <Self as #base::Fields>::describe_fields(reach, &mut record);
                #base::Shape::Record(record)
            }
        }
    })
}
