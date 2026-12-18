//! An agent's todos, each by its state's mark: the one in progress stands out, and shows as
//! stopped once its turn has failed.

use leptos::prelude::*;
use skyhook_display::session::{TodoItem, TodoStatus};

use super::{Glyph, StateGlyph};

#[component]
pub fn TodoList(
    #[prop(into)] todos: Signal<Vec<TodoItem>>,
    /// The agent's turn failed.
    #[prop(into)]
    failed: Signal<bool>,
) -> impl IntoView {
    view! {
        <ul class="todo-list">
            {move || {
                let failed = failed.get();
                todos.get().into_iter().map(|todo| {
                    let (glyph, class) = match todo.status {
                        TodoStatus::Completed => (Glyph::Done, "todo-list-item todo-list-done"),
                        TodoStatus::InProgress if failed => (Glyph::Failed, "todo-list-item todo-list-live"),
                        TodoStatus::InProgress => (Glyph::Working, "todo-list-item todo-list-live"),
                        TodoStatus::Pending => (Glyph::Pending, "todo-list-item"),
                    };
                    view! {
                        <li class=class>
                            <span class="todo-list-mark"><StateGlyph glyph=glyph size=12/></span>
                            <span>{todo.text.to_string()}</span>
                        </li>
                    }
                }).collect_view()
            }}
        </ul>
    }
}
