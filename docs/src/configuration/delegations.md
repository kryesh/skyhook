# Delegations

A delegation names the model a session runs on and the models its agents may choose for the
children they start, each described by a hint. A person selects a delegation, or a model alone,
wherever a model is chosen.

```yaml
default_delegation: alpha
delegations:
  alpha:
    model: alpha/large
    children:
      alpha/large: "Hard reasoning across many files; slow"
      alpha/small: "Quick lookups and summaries; cheap"
  beta:
    model: beta/coder
    children:
      beta/coder: "Focused code edits"
      beta/mini: "Bulk renames and boilerplate"
```

- `model` is required: the model a session that selects the delegation runs on. It is always a
  `provider/model`, never another delegation.
- `children` maps a model to its hint: what an agent in the delegation is offered for a child,
  in the order written, each described by this delegation's hint. A hint may not be blank. The
  same model may be described otherwise in another delegation.

## What a delegation decides

Selecting a delegation runs the session's root on its `model`, and offers every agent the
session starts, at any depth, the delegation's children: the `agent` tool's `model` choice lists
them with their hints. A child that names no model runs on its parent's.

Selecting a model alone runs the root on that model, and its agents are offered no model to
choose: each child runs on its parent's model.

The selection can change with each message. A switch changes what the root runs on and what it
is offered from its next request; the root keeps its prompt and history. A delegation's `model`
is what selecting it starts the root on: picking the delegation the root already runs in keeps
the model it runs on, and offers its agents the delegation as configured now. An agent is offered
what the agent that started it was offered, so the agents already running, and every agent they
start, keep their delegation; what the root starts after a switch is offered the new one.
When a retained child restarts after reopening, it gets the models its own delegation offers
now, or no choice if that delegation is gone.

## Selecting one

The terminal's `/model` picker lists the delegations first, each marked with the model it starts
on, then the models. `--delegation NAME` selects a delegation as `--model` selects a model; the
two cannot be given together. A new session starts on, in order: what the command line names,
the last selection submitted in the workspace (terminal only), `default_delegation`,
`default_model`, and the first model of the first provider.

## Layering

`delegations` is a map of named entries: a later layer's entry replaces the earlier one of its
name whole, and entries of other names are kept. On a terminal, the workspace's file lays over the
user's; on a [server](../guide/server.md), an account's layer lays over the system's. A tethered
command line's file defines no delegations.

## What is left out

A delegation whose `model` is not configured is not offered. A child that is not configured is
left out of its delegation. A `default_delegation` that names no offered delegation leaves new
sessions on `default_model`. None of these refuses the configuration: each session it opens
starts with a warning naming what was left out, which the terminal shows as the session opens
and a batch job records as a startup warning.

A session reopened after its root's delegation changed adopts the configured children with its
next message, and keeps the model its root runs on. If the delegation is no longer offered,
it stays selected but unavailable. Choose a delegation or a model, even to run on that same
model alone, or restore the delegation and reopen. The session warns of either change on open.
