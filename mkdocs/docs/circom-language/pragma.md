# Pragma

## Version pragma

All files with .circom extension should start with a first `pragma` instruction specifying the compiler version, like this: 

```text
pragma circom xx.yy.zz;
```

This is to ensure that the circuit is compatible with the compiler version indicated after the `pragma` instruction. Otherwise, the compiler throws a warning.

If a file does not contain this instruction, it is assumed that the code is compatible with the latest compiler's version and a warning is thrown.

## Custom templates pragma

Since circom 2.0.6, the language allows the definition of custom templates (see [this](../circom-language/templates-and-components.md#custom-templates) for more information). This `pragma` allows the circom programmer to easily tell if it's using custom templates: if any file declaring a custom template or including a file declaring any custom template doesn't use this `pragma`, the compiler will produce an error. Moreover, it will inform the programmer about which files should include this pragma.

To use it simply add the following instruction at the beginning (and after the version `pragma`) of the .circom files that needs it:

```text
pragma custom_templates;
```

## Prime pragma

A circuit is compiled for the prime field selected with the option `--prime` (by default, `bls12381`). Some templates are only correct for some primes (for instance, those working with the Baby Jubjub curve or with the Poseidon constants are only valid for `bn128`), while others work for any prime. This `pragma` allows the circom programmer to declare the primes for which the templates and functions of a file are valid. It is added at the beginning of the file, in one of the following ways:

```text
pragma prime generic;
```

The file is valid for every prime.

```text
pragma prime bn128;
pragma prime bn128, bls12381, goldilocks;
```

The file is only valid for the listed primes (`bn128`, `bls12377`, `bls12381`, `goldilocks`, `grumpkin`, `pallas`, `secq256r1` or `vesta`).

A file can include only one `pragma prime`. The compiler checks every file of the project against the prime selected with `--prime`:

- If a file declares a list of primes that does not contain the selected prime, the compiler produces an error.
- If a file declares a name that is neither `generic` nor one of the primes above, the compiler produces an error.
- If a file includes more than one `pragma prime`, the compiler produces an error and suggests a single directive with all the declared primes.
- If a file declares `generic` together with other primes, or declares the same prime more than once, the compiler produces a warning: the redundant primes should be removed.
- If a file does not include this `pragma`, the compiler produces a warning. When the selected prime is not `bn128`, the warning also says that the file may come from an old version of circomlib, written only for `bn128`, and that it may not be correct for the selected prime.

Besides, whenever a circuit is compiled for `bn128`, the compiler produces a warning about its security.

`prime` and `generic` are not reserved keywords: they can still be used as identifiers.
