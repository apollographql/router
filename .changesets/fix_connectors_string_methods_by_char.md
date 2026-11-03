### Connector string methods count characters instead of bytes

`->slice`, `->size`, `->get` and `->has` now count characters rather than bytes on strings, matching `->first` and `->last`. Results change for non-ASCII strings: `"é"->size` is now `1` (it was `2`). A `->slice` whose start is after its end now returns an empty string or array.

By [@inanna-apollo](https://github.com/inanna-apollo), [@dariuszkuc](https://github.com/dariuszkuc) and [@benjamn](https://github.com/benjamn)
