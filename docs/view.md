# Views

A UI as nested Scheme forms. `examples/design-board.scm` and `scheme/stage-sidebar.scm` are worked examples.

```scheme
(define-module (my counters)
  #:pure
  #:use-module (hearth pure)
  #:use-module (hearth view)
  #:export (counters))

(define-component (counter name)
  (with-state ((n 0))
    (row #:gap 'small #:align "center"
      (text name #:grow 1)
      (button n #:press (lambda () (set! n (+ n 1)))))))

(define-component (counters names)
  (column #:fill 'surface #:pad 'medium
    (each (name names #:key name) (counter name))))
```

## Writing components

| Form | Meaning |
| --- | --- |
| `(row child ...)`, `(column child ...)` | Flex containers |
| `(scroll child ...)` | A column that scrolls; give it a height, or `#:grow 1 #:basis 0 #:min-height 0` |
| `(overlay child ...)` | Put last in a container, a column that covers it and takes no space there; what is beneath gets no clicks. Children are centred |
| `(text part ...)` | Strings and numbers joined into one string |
| `(button part ...)` | A row with one label and the container options; see below |
| `(dot tone)`, `(dot tone size)` | A filled circle, 8 pixels wide by default |
| `(divider)`, `(divider tone)` | A 1 pixel line across a column |
| `(spacer)` | Takes the free space |
| `(icon "name")` | A glyph of the theme's icon font, 18 pixels unless `#:size` says otherwise; nothing when the theme lacks it |
| `(part "name")` | Something the theme draws: `"spinner"`, `"rule"` or one of its own |
| `(image picture [opacity])` | `picture` as the renderer takes it, such as `'((asset . "art/moon.png"))` |
| `(path commands width height [stroke])` | A filled shape, or a line `stroke` wide |
| `(document format markup)` | Typeset `"markdown"`, `"org"` or `"notification"` |
| `(native fields)` | Any one node of the renderer's ([protocol.md](protocol.md)), without its key and parent |
| `(embed nodes)` | Several of them. Their keys stay as they are and must be unique in the scene; a key or parent that is missing is filled in |
| `(each (item items #:key key) view)` | One view per item; its state follows `key`, a string, symbol or number |
| `(define-component (name . parameters) body ...)` | `lambda*` parameters; the body returns one view |
| `(with-state ((name init) ...) body ...)` | Variables kept between renders; only an action may `set!` them |

Options and children may be mixed. A child that is `#f`, `'()` or unspecified draws nothing and
leaves its siblings' keys alone, so `(and test view)` is safe. Lists of children are spliced.

| Options | Taken by | Values |
| --- | --- | --- |
| `#:grow` `#:shrink` | everything | a number |
| `#:width` `#:height` `#:min-…` `#:max-…` `#:basis` | everything | pixels, `"50%"` or `"auto"` |
| `#:self` | everything | `"start"` `"center"` `"end"` `"stretch"` |
| `#:at` | everything but components | `#(x y)` in the container it is in, taking no space there; put it before what it goes behind |
| `#:glide` | everything but components | milliseconds it takes to move when `#:at`, or its place in the layout, changes |
| `#:enter` `#:leave` | everything but components | milliseconds to fade in when added to a container that was already there, and out when dropped from one that stays |
| `#:ease` | containers, `text`, `icon` | milliseconds a change of colour takes |
| `#:align` | containers | as `#:self`; `"stretch"` by default |
| `#:justify` | containers | `"start"` `"center"` `"end"` `"between"` `"around"` |
| `#:wrap` | containers | `#t` moves children that do not fit to a new line |
| `#:gap` `#:pad` | containers | pixels or a spacing; `#:pad` also `#(top right bottom left)` |
| `#:fill` `#:border` `#:hover` `#:focus` | containers | a colour, or `#f` for none; borders are 1 pixel wide. `#:focus` is the fill while it, or what it is in, has the keyboard |
| `#:radius` | containers | pixels |
| `#:lift` | containers | pixels to rise under the pointer and sink when pressed |
| `#:press` | containers | a procedure without arguments, or any value the host understands |
| `#:input` | containers | the same for every other event it gets, `press`, `drag`, `release`, `scroll`, `text`, `keypress`: a procedure of the event, or a value the host gets with it. May go with `#:press` |
| `#:tip` | containers with either | a string shown while the pointer rests on it |
| `#:autofocus` | containers with either | `#t` gives it the keyboard when it appears |
| `#:capture` | containers with `#:input` | a list of `"Escape"` and `"Tab"`, which it then gets as a `keypress` instead of closing the panel or moving on; or `#f` |
| `#:tone` | `text`, `icon`, `part`, `native` and what builds on it | a colour |
| `#:focus` | `text`, `icon` | its colour while what it is in has the keyboard |
| `#:size` | `text`, `icon` | pixels or a font size |
| `#:filled` | `icon` | `#t` for the filled glyph |
| `#:weight` `#:family` `#:spacing` | `text` | 100 to 900; a font name; pixels between letters |
| `#:overflow` | `text` | `"ellipsis"` (default), `"clip"` or `"wrap"` |

- Colours: `background surface surface-raised primary primary-soft on-primary accent text
  text-muted danger on-danger scrim`, `(tint 'primary 0.3)` for one at an opacity, or a linear RGBA
  vector. A host may add names.
- Roles, colours that follow from those unless the theme says otherwise: `edge` and `tip-edge` round
  controls and tips, `rule`, `press-focus`, `track` `track-edge` `thumb` of sliders and switches, and
  `row` `row-edge` `row-hover` `row-selected` for lines of a form.
- Spacings: `extra-small` 4, `small` 8, `medium` 12, `large` 16, `large-increased` 20, `extra-large` 28.
- Font sizes: `small` 11, `smaller` 12, `normal` 13, `larger` 15, `large` 18, `extra-large` 28.

A component also takes the "everything" options where it is used, as in `(counter "x" #:grow 1)`;
they override those of the view its body returns. A wrong, repeated or valueless option is an
error when the form is expanded, or when it runs if passed with `apply`.

- Colour, spacing and font size names are symbols: `#:pad 'medium`, `#:size 'large`.
- `row`, `column`, `scroll`, `overlay` and `button` are containers. Children shrink by default: give a part that must
  keep its size `#:shrink 0`, and one that should share a row evenly or wrap its text
  `#:grow 1 #:basis 0 #:min-width 0`. What does not fit spills over, except in a `scroll`.
- A `button` has a `surface-raised` fill, radius 7 and `#(4 10 4 10)` padding, and picks a label
  colour that reads on its fill. For any other label, use a `row` with `#:press`.
- Anything with `#:press` is tinted under the pointer; `#:hover` picks another colour. With one inside
  another, only the innermost is pressed.
- An action sees the current state, not that of the render it came from. A component may pass
  one that sets its own state to a child: `(item "x" (lambda () (set! selected "x")))`. The child then
  runs whenever its parent does, and keeps its own state.

## The component library

`(hearth components)` has the controls and layouts panels share. It names roles and never how they
look; a theme sets those with `theme-roles-set!`, `theme-icons-set!` and `theme-parts-set!` of
`(hearth theme)`, and the `panel` spacing.

| For | Components |
| --- | --- |
| Buttons | `(pill label action #:tone #:size #:glyph #:busy? #:tip #:pad)`, `(icon-button glyph label action #:checked? #:fill #:tone #:size #:icon-size #:busy?)` |
| Text | `(title label)`, `(heading label #:tone #:size)`, `(caption label #:tone #:overflow)`, `(labelled name detail)`, `(rule)`, `(spinner #:size #:tone)` |
| Boxes | `(panel-body width #:gap child ...)`, `(card #:tone #:pad #:input child ...)`, `(notice name detail)`, `(placeholder glyph label #:detail)`, `(confirmation question detail confirm cancel #:label #:tone #:width)` |
| Choices | `(switch on? action)`, `(toggle-row label on? action #:detail)`, `(radio checked?)`, `(radio-row label checked? action #:detail)` |
| Amounts | `(slider action fraction #:step #:tone)`, `(progress fraction #:tone #:height)` |
| Forms | `(form row ...)`, `(section label #:first?)`, `(note label #:tone)`, `(form-row #:press #:input #:selected? child ...)`, `(form-toggle label on? action #:detail)`, `(form-link glyph label action #:detail)`, `(form-info label value)`, `(form-item label action #:detail #:picture #:glyph #:selected? child ...)`, `(form-stepper label value action #:from #:to #:step #:show #:detail)`, `(form-select label options current action #:detail)`, `(form-slider glyph label shown fraction action #:step)`, `(form-field label text cursor action #:hint #:mask #:detail)` |

An action of `#f` disables a control. One that picks a value adds it to its action:
`(slider '(volume 3) 0.4)` gives `(volume 3 0.52)`, a select the number of the option.

These are ordinary views, so a panel without repeated or stateful parts needs no component of its
own: build the view where the nodes are asked for. `(hearth panel-view)` turns it into those nodes:

| Procedure | For the hook |
| --- | --- |
| `(panel-view-nodes! drawing key view #:focus? #:still?)` | `panel-nodes`; `drawing` is one `(make-panel-view)` per panel |
| `(panel-view-event! drawing key-or-message perform)` | `panel-activate!` and `panel-input!`. `(perform action message)` gets actions that are data; `#f` means the view had no part in it |
| `(panel-view-stale? drawing message)` | `panel-input-stale?`, needed with sliders and text |

## Component modules

`define-component` works only in a `#:pure` module that uses nothing but `(hearth pure)`,
`(hearth view)` and other such modules. `(hearth pure)` is ordinary Scheme (`match`, SRFI-1,
strings, `format #f`) without anything that changes or differs between runs:

- no clock, random numbers, files, output, parameters, hash tables or mutation;
- `set!` works on `with-state` variables only;
- `define-record-type` makes records without setters: `(define-record-type <item> (make-item name) item? (name item-name))`;
- `eq?` and `eqv?` are `equal?`, and `assq` and `memq` follow.

Pass such values in as arguments. This guards against mistakes; it is not a sandbox. The one gap is
a host that changes data after passing it in.

`define-unchecked-component` works in any module and leaves all of this to its author.

## Hosts

`(hearth view-host)` draws in two halves, which may be in different processes:

| Procedure | Meaning |
| --- | --- |
| `(expand-view view #:key #:store)` | Runs components. `expansion-tree` is plain data, `(TYPE KEY OPTIONS . CHILDREN)`; `expansion-actions` and `expansion-inputs` are `((KEY . ACTION) ...)` |
| `(paint-tree tree #:painter #:name #:context #:finish)` | `painting-nodes` for the renderer ([protocol.md](protocol.md)) and `painting-presses`, `((NODE-KEY . KEY) ...)`. `#:name` replaces the root's key, so that several trees can share a scene |
| `(render-view view ...)` | Both, with `rendering-nodes`, `rendering-actions`, `rendering-inputs` and `rendering-sources` |
| `(check-tree tree #:key #:most-nodes #:most-text)` | The tree, or an error unless `expand-view` could have made it |

Keep one `make-view-store` and one `make-painter` per place a view is drawn. A tree holds colour
names, not colours, and `(press . #t)` where there is an action, so actions never leave the
process that made them. For a tree from another process, call `check-tree`, paint it, and send back
only the pressed KEY; an unknown colour name fails while painting.

Weft's `view` zones work this way: an agent calls `view-show!` in the isolated workspace, which runs
the components with `(hearth pure)`, `(hearth view)`, `(hearth components)` and `(hearth view-tree)`,
and the stage paints what arrives. `(hearth view-wire)` has the JSON form. Weft loads these five
modules and nothing else of Hearth's, so they must not import anything outside themselves and Guile.
Such a tree cannot use `native` or what builds on it, and its `#:input` and `#:tip` do nothing.

A render takes effect only if it succeeds: after an error, state, kept drawings and actions are
those of the last good one. State that a successful render does not reach is dropped.

## Reuse

A component is not run again while its arguments, the state it read and its definition are
unchanged. Data is compared by value; procedures, and objects that can change, by identity. When only a
component inside it changed, that one runs and the rest is kept. Painting keeps the nodes of every
unchanged part, and starts over when the theme or `#:context` changes: put there whatever
`#:finish` or your own `current-tones` depends on.

In component modules this is exact by construction. For unchecked ones, `(verify-views #t)` also runs
every body without reuse and fails when the result differs; the stage tests run with it. After
redefining a plain procedure that bodies call, call `forget-drawings!`.
