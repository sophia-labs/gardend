# Modified copy of sparopt 0.3.6

Sources are from the published sparopt 0.3.6 crate, SHA-256
aed7a854b8ea67618f8ce69aabb0e904d7704226060e9d5a2930eb3136c3fa3b.
The MIT and Apache-2.0 license texts come from Oxigraph commit
45e892308368d8b2c271d06dc04de17dfb6de80f, directory lib/sparopt for
the source and repository root for the licenses. Garden commit cf12769
imports those files unchanged.

The sole change is to GraphPattern::group in src/algebra.rs. An optimizer
can discard explicit groups over empty input. The implicit group must
still run the accumulators, just as in the evaluator when the input
is only discovered to be empty at runtime. Test COUNT, GROUP_CONCAT
and HAVING with empty VALUES and compare with the W3C empty group cases
before removing the patch on upgrade.
