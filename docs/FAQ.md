# Questions

**Costs and models:** [what it costs](#what-does-it-cost) · [which model](#which-model-should-i-use) ·
[local models](#can-i-use-a-model-on-my-own-machine) · [subscriptions](#can-i-use-my-chat-subscription)<br>
**Safety:** [is it safe to run](#is-it-safe-to-run) · [is the code good](#can-i-trust-what-it-builds) ·
[where my code goes](#where-does-my-code-go) · [what it may do](#can-it-publish-buy-or-delete-something)<br>
**Use:** [when to use it](#when-is-it-the-right-tool) · [existing code](#can-it-work-on-code-i-already-have) ·
[Windows and macOS](#does-it-run-on-windows-or-macos) · [who owns the result](#who-owns-what-it-builds) ·
[the name](#what-does-the-name-mean)

## What does it cost?

Andaime is free. You pay your model provider and your machines.

How much a project costs depends on the model, its prices, the size of the product and the number of agents. We give no
number, because we would have to guess yours. Do this instead: set a [daily limit](GUIDE.md#a-daily-spending-limit), begin
with [a small team](QUICKSTART.md#4-make-the-project-with-a-small-team), and look at **Providers and limits** after an hour.

## Which model should I use?

One that calls tools well. That matters more than anything else. Many projects of this kind use two: a cheaper one with
much room for the builders, and a stronger one that plans and reviews. [Providers](PROVIDERS.md) says what a model must be
able to do and how to measure one.

If your product has web pages, take at least one model that can read pictures.

## Can I use a model on my own machine?

Yes, if your server speaks the OpenAI chat API with tool calls. [An example](PROVIDERS.md#a-server-of-your-own). Expect
it to go slowly: every agent waits for the same graphics card.

## Can I use my chat subscription?

No. Andaime needs an API key. A subscription to a chat website is something else.

## Is it safe to run?

It runs commands that a model wrote. So treat its machines as machines where strangers may type:

- Keep containers on (`[sandbox] enabled = true`). The installer turns them on; without it they are off.
- Give workers machines that hold nothing else of value.
- Give a project a list of sites if there is something in your network that it should not reach.

[The security model](ARCHITECTURE.md#security-model) says what is protected, and what is not.

## Can I trust what it builds?

Not blindly. A change is tested and read by a second agent, and that catches a lot. It does not catch everything: a test
covers only what somebody thought of, and a model that reviews has the same blind spots as one that writes. Read what
matters yourself, above all sign-in, payments, personal data and anything that deletes.

## Where does my code go?

To your own controller and workers, and to the model providers you name: they get what agents read and write, also your
code. Read what your provider does with it. Web searches go to public search services, or first to your own if you set one
up. Andaime itself sends nothing to its author; there is no telemetry.

## Can it publish, buy or delete something?

Not by itself. It has no access to your accounts, servers or domains unless you give it one. If you give it a key through
[a service with a hidden key](GUIDE.md#services-with-a-hidden-key), it can do what your rules allow, and nothing else.
Without containers, or with the network open, think about what else those machines can reach.

## When is it the right tool?

When there is much to build, and you can say what the result must do. A product with twenty goals keeps many agents busy
side by side.

It is the wrong tool for one small change, for a question about code, or when you want to decide each step. A coding agent
in your terminal does that better, such as [Codado](https://github.com/kaikesouthier/codado), by the same author.

## Can it work on code I already have?

Yes. [Bring it to the controller](GUIDE.md#take-the-code) and choose **Import project**, before the project starts. It
then builds on what is there. Say in the brief what exists and what must stay as it is. Files that nobody may touch can be
[locked](GUIDE.md#your-own-checks-and-the-merge-gate).

Your own repository is not changed. You [fetch the result](GUIDE.md#take-the-code) and merge it when you like it.

## Does it run on Windows or macOS?

The panel runs in any modern browser. Workers need Linux, because agents work in Linux containers. The controller is made
for Linux with systemd. On another system, use a virtual machine with Linux.

## Who owns what it builds?

Andaime claims nothing. Its own licence, MIT, covers Andaime and not what it makes for you. Your model provider's terms
may say something about the output, and so may the law where you live. What agents install, such as libraries, keeps its
own licence: look at that before you publish.

## What does the name mean?

*Andaime* is Portuguese for scaffolding: what stands around a house while many people build it, and is gone when it is
done. You say it "un-DYE-mee".
