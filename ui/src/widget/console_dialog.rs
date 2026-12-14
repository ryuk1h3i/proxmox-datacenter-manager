use pwt::prelude::*;
use pwt::props::{ContainerBuilder, WidgetStyleBuilder};
use pwt::widget::{ActionIcon, Dialog, Tooltip};

const CONSOLE_STYLE: &str = include_str!("console_dialog.css");

#[derive(Properties, PartialEq)]
pub(crate) struct ConsoleDialogProps {
    pub title: AttrValue,
    pub console: Html,
    pub on_close: Callback<()>,
    #[prop_or_default]
    pub separate_tab: bool,
}

#[yew::function_component]
pub(crate) fn ConsoleDialog(props: &ConsoleDialogProps) -> Html {
    let maximized = yew::use_state(|| false);
    let content = yew::use_node_ref();
    let (icon, label) = if *maximized {
        ("fa fa-compress", tr!("Restore console size"))
    } else {
        ("fa fa-expand", tr!("Maximize console"))
    };

    let mut dialog = Dialog::new(props.title.clone())
        .min_width("min(900px, calc(100vw - 24px))")
        .min_height("min(650px, 85vh)")
        .max_width("calc(100vw - 24px)")
        .max_height("90vh")
        .draggable(!*maximized)
        .resizable(!*maximized)
        .auto_center(!*maximized)
        .on_close(props.on_close.clone())
        .with_tool(
            Tooltip::new(
                ActionIcon::new(icon)
                    .tabindex(0)
                    .aria_label(label.clone())
                    .on_activate({
                        let maximized = maximized.clone();
                        move |_| maximized.set(!*maximized)
                    }),
            )
            .tip(label),
        );

    if props.separate_tab {
        let label = tr!("Open console in a new tab");
        dialog.add_tool(
            Tooltip::new(
                ActionIcon::new("fa fa-external-link")
                    .tabindex(0)
                    .aria_label(label.clone())
                    .on_activate({
                        let content = content.clone();
                        move |_| {
                            let Some(src) = content
                                .cast::<web_sys::Element>()
                                .and_then(|element| element.query_selector("iframe").ok().flatten())
                                .and_then(|iframe| iframe.get_attribute("src"))
                                .filter(|src| src.starts_with("/?"))
                            else {
                                return;
                            };
                            let _ = gloo_utils::window()
                                .open_with_url_and_target_and_features(&src, "_blank", "noopener");
                        }
                    }),
            )
            .tip(label),
        );
    }

    dialog
        .with_child(html! {
            <div ref={content} class={classes!("pdm-console-content", "pwt-flex-fit", (*maximized).then_some("pdm-console-maximized"))}>
                <style>{CONSOLE_STYLE}</style>
                {props.console.clone()}
            </div>
        })
        .into()
}
