---
title: Your first hunt
about: From nothing to a finished change, in a project you already have.
art: crouch
---
## Try it with no key

Teumi has a pretend model built in. It needs no account and no network, and it runs a short scripted demo so you can see the parts move. Run it in an empty folder, because the demo writes a file.

```sh
mkdir /tmp/den && cd /tmp/den
teumi "look around" --provider mock
```

## Now for real

1. Go to a project that is in git, with your own work committed.
2. Start Teumi.

```sh
cd my-project
teumi
```

The first time, it asks for a provider and a key, then which model to use. More on that in [Models and keys](@models).

3. Ask for something small that you can check.

```text Things to ask
Explain how a request gets from the router to the database.
The date on the invoice page is a day off. Find out why and fix it.
Add a test for the empty cart.
```

4. Read the answer, then look at the change yourself.

```text In Teumi
/diff
```

5. If you like it, `/commit` writes the commits for you. If you don't, `/rewind` takes it back.

> fox: Tell me how you'll know it worked. "Fix the login test" is good. "Fix login, and `npm test` should pass" is better, because then I can check it too.

## One job, no app

Put the job in quotes and Teumi does it, prints the answer and stops. This is good for scripts.

```sh
teumi "which files import the old date library?"
teumi "what is wrong in this picture?" --attach screenshot.png
```

The last lines show what it used and an estimate of the cost.
