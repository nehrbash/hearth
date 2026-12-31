# Views

`(hearth view)` describes a UI as nested Scheme forms and lowers them to keyed layout nodes
([protocol.md](protocol.md)). `scheme/stage-sidebar.scm` is the worked example.

```scheme
(define-component (counter name)
  (with-state ((n 0))
    (row #:gap 'small #:align "center"
      (text name #:grow 1)
      (button (number->string n) #:press (lambda () (set! n (+ n 1)))))))

(define-component (counters names)
  (column #:fill 'surface #:pad 'medium
    (each (name names #:key name) (counter name))))
```

| Form | Meaning |
| --- | --- |
| `row`, `column`, `scroll` | Flex containers; options and children may be mixed |
| `text` | Its children joined into one string |
| `button`, `dot`, `divider`, `spacer` | Built from the forms above |
| `(each (item items #:key key) view)` | One view per item, whose keys and state follow `key` |
| `(define-component (name . parameters) body ...)` | `lambda*` parameters; the body returns one view and runs at every render |
| `(with-state ((name init) ...) body ...)` | Variables kept between renders; `set!` changes them |
| `(define-element name group construct)` | A new element: `(construct source options children)` returns its view; `group` is the options it takes, `flex`, `box`, `container` or `text` |

Options: the flex fields of the protocol, with hyphens (`#:min-height`); `#:gap` and `#:pad`, which
take pixels or a theme spacing; `#:fill`, `#:border`, `#:hover` and `#:tone`, which take a theme
colour name or a linear RGBA vector; `#:radius`, `#:size`, `#:face`, `#:overflow`, `#:press`, `#:key`.
A wrong, repeated or valueless option is refused when the form is expanded, as is a keyword a
component does not take. Options passed with `apply` are checked when they run.

A child that is `#f`, `'()` or unspecified draws nothing and leaves its siblings' keys alone, so
`(and test view)` is safe anywhere. A component with keywords and a rest parameter can pass the
rest on as children. To size a component where it is used, wrap it: `(row #:grow 1 (item "x"))`.

`(render-view view #:key key #:store store)` returns the nodes, the `(KEY . ACTION)` list and, for
each node, the component and source location that drew it. An action is any value; the host
decides what it means. Keep one `make-view-store` per place a view is drawn: state that a render
does not reach is dropped. `current-tones` maps colour names, `theme-color` by default.

## Reuse

A component is not run again while everything its output depends on is unchanged:

- its arguments, compared with `equal?`; a new closure counts as a change;
- the state its body read, its own or another component's, by version;
- its place in the tree, the theme, the component definitions and the host's `#:context`.

When only a component inside it changed, that one is drawn again and the rest is kept. A kept
node is the same object as before.

This is exact as long as a body reads nothing else that can change: no clock, no file, no mutable
global, and no data that is modified in place. Pass such values as arguments. Setting state while
drawing is an error. `(verify-views #t)` draws what would be reused and fails when the result
differs; the stage tests run with it. After redefining a plain procedure that bodies call, call
`forget-drawings!`; redefining a component needs nothing.

A host that passes `#:finish` or its own `current-tones` puts what they depend on in `#:context`.
