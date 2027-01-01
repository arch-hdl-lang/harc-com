# Vendored bus stdlib

Bus declarations vendored from [`arch-hdl-lang/arch-com/stdlib/`](https://github.com/arch-hdl-lang/arch-com/tree/main/stdlib).
HARC's `use BusAxiLite;` (etc.) resolves to one of these files via the
search-path scan in `src/main.rs::resolve_use_imports`.

| File | Source |
|---|---|
| `BusAxiLite.arch` | `arch-com/stdlib/BusAxiLite.arch` |
| `BusAxiStream.arch` | `arch-com/stdlib/BusAxiStream.arch` |
| `BusApb.arch` | `arch-com/stdlib/BusApb.arch` |

## Refreshing

These are point-in-time snapshots. Re-sync from a sibling arch-com
clone:

```sh
cp ../arch-com/stdlib/Bus*.arch stdlib/
```

## Search order

Imports resolve relative to each importing file. See
[Source semantic checking](../docs/semantic-checking.md#strict-imports) for the
strict resolution rules and search order. Missing imports are errors;
`HARC_LIB_PATH` supplies additional library roots.
