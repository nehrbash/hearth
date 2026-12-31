(define-module (hearth view-host)
  #:use-module (hearth theme)
  #:use-module (hearth view-tree)
  #:use-module (ice-9 match)
  #:use-module (rnrs bytevectors)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:re-export (make-view-store expand-view verify-views forget-drawings!
               expansion-tree expansion-actions expansion-inputs expansion-sources)
  #:export (make-painter paint-tree check-tree render-view current-tones
            painting-nodes painting-presses
            rendering-nodes rendering-actions rendering-inputs rendering-sources))

;; Paints the trees of (hearth view-tree) as keyed renderer nodes.

(define current-tones (make-parameter theme-color))

(define (tone-mix from to amount)
  "FROM moved AMOUNT of the way to TO, judged by eye rather than in linear light."
  (define (channel i)
    (expt (+ (* (- 1 amount) (expt (vector-ref from i) (/ 2.2)))
             (* amount (expt (vector-ref to i) (/ 2.2))))
          2.2))
  (vector (channel 0) (channel 1) (channel 2) (vector-ref from 3)))

(define-record-type <painter> (%make-painter tree groups names count tones context) painter?
  (tree painter-tree set-painter-tree!)              ; the last one painted
  (groups painter-groups)                            ; KEY -> (TREE PARENT . PIECES)
  (names painter-names)                              ; keys too long for the renderer -> short ones
  (count painter-count set-painter-count!)           ; short names given so far
  (tones painter-tones)
  (context painter-context set-painter-context!))
(define (make-painter) (%make-painter #f (make-hash-table) (make-hash-table) 0 (make-hash-table) #f))

(define-record-type <painting> (make-painting nodes presses) painting?
  (nodes painting-nodes)       ; the root first
  (presses painting-presses))  ; (NODE-KEY . TREE-KEY) for each that takes a press or other input

(define tree-type car)
(define tree-key cadr)
(define tree-options caddr)
(define tree-children cdddr) ; of a leaf, its one value

(define (find-by-key trees)
  "A procedure that finds one of TREES by key, trying first where it is told to look."
  (let ((table #f))
    (lambda (key guess)
      (if (and (pair? guess) (equal? key (tree-key (car guess))))
          (car guess)
          (begin
            (unless table
              (set! table (make-hash-table))
              (for-each (lambda (tree) (hash-set! table (tree-key tree) tree)) trees))
            (hash-ref table key))))))

(define (share new old)
  "NEW, with every part that equals the part of OLD under the same key replaced by it."
  (cond
    ((not old) new)
    ((eq? new old) old)
    ((or (leaf-type? (tree-type new)) (leaf-type? (tree-type old))) (if (equal? new old) old new))
    (else
     (let* ((find-old (find-by-key (tree-children old)))
            (shared (let loop ((children (tree-children new)) (guess (tree-children old)) (out '()))
                      (if (null? children)
                          (reverse out)
                          (loop (cdr children) (if (pair? guess) (cdr guess) '())
                                (cons (share (car children) (find-old (tree-key (car children)) guess)) out))))))
       (if (and (equal? (list-head new 3) (list-head old 3))
                (= (length shared) (length (tree-children old)))
                (every eq? shared (tree-children old)))
           old
           (append (list-head new 3) shared))))))

(define key-limit 96)

(define* (paint-tree tree #:key (painter (make-painter)) name context still? (finish identity))
  "The renderer's nodes for TREE. PAINTER keeps what did not change since its last tree. FINISH
completes each node; what it or `current-tones' depends on belongs in CONTEXT. NAME replaces the
root's key in those of the nodes, so that trees made with the same one can share a scene. With
STILL? nothing glides, comes in or fades out."
  (define groups (painter-groups painter))
  (define names (painter-names painter))
  (define tones (painter-tones painter))
  (define missed? #f)

  ;; The renderer takes keys of at most 128 bytes. "#" starts no path segment, so a short name
  ;; equals no path, and no number is used twice.
  (define root-key (tree-key tree))
  (define root-name (or name root-key))
  (define (node-key key)
    (let ((full (string-append root-name (substring key (string-length root-key)))))
      (if (<= (bytevector-length (string->utf8 full)) key-limit)
          full
          (or (hash-ref names key)
              (let ((short (string-append root-name "/#" (number->string (painter-count painter)))))
                (set-painter-count! painter (+ 1 (painter-count painter)))
                (hash-set! names key short)
                short)))))

  (define (tone name)
    (match name
      (#(base opacity) (with-opacity (tone base) opacity))
      ((? vector?) name)
      (_ (or (hashq-ref tones name)
             (let ((color ((current-tones) name))) (hashq-set! tones name color) color)))))
  (define (with-opacity color opacity)
    (vector (vector-ref color 0) (vector-ref color 1) (vector-ref color 2) opacity))

  (define (space value) (if (symbol? value) (theme-spacing value) value))

  (define (flex options)
    (define (field option name convert)
      (match (assq option options) (#f '()) ((_ . value) (list (cons name (convert value))))))
    (append (field 'gap 'gap space) (field 'pad 'padding space)
            (if (assq-ref options 'at) '((position . "absolute") (left . 0) (top . 0)) '())
            (append-map (match-lambda ((option . name) (field option name identity))) flex-options)))

  (define (in-flow? tree)
    (not (or (eq? 'overlay (tree-type tree)) (assq-ref (tree-options tree) 'at))))

  ;; A lifted state replaces the offset, so it has to repeat the place. EASED? says whether the
  ;; node itself has the colour that `#:ease' is about.
  (define* (motion options #:key eased? sized?)
    (let* ((at (assq-ref options 'at)) (lift (assq-ref options 'lift))
           (glide (and=> (assq-ref options 'glide) (lambda (ms) (if still? 0 ms))))
           (raised (lambda (by) (match (or at #(0 0)) (#(x y) (vector x (+ y by))))))
           (transitions
            (append (cond ((and glide at) `((offset . ,glide)))
                          (glide `((place . ,glide) ,@(if sized? `((size . ,glide)) '()) (easing . "out_cubic")))
                          (else '()))
                    (if (and lift (not (and glide at))) '((offset . 80)) '())
                    (if eased? (ease options) '()))))
      (append (if at `((offset . ,at)) '())
              (if (null? transitions) '() `((transitions . ,transitions)))
              (match (and (not still?) (assq-ref options 'enter))
                (#f '())
                (ms `((enter . ((ms . ,ms) (offset . #(0 8)))))))
              (match (and (not still?) (assq-ref options 'leave)) (#f '()) (ms `((leave . ,ms))))
              (if lift
                  `((states . ((hover . ((offset . ,(raised (- lift))))) (pressed . ((offset . ,(raised lift)))))))
                  '()))))

  (define (ease options)
    (match (assq-ref options 'ease) (#f '()) (ms `((color . ,(if still? 0 ms))))))

  (define (veil alpha) (with-opacity (tone 'text) alpha))

  (define (states . entries)
    (match (filter identity entries) (() '()) (entries `((states . ,entries)))))
  (define (focus-state options)
    (match (assq-ref options 'focus) (#f #f) (name `(focus . ((color . ,(tone name)))))))

  (define (box-paint options)
    `((color . ,(match (assq-ref options 'fill) (#f (veil 0)) (name (tone name))))
      (radius . ,(or (assq-ref options 'radius) 0))
      ,@(match (assq-ref options 'border)
          (#f '())
          (name `((border . ,(vector 1 (tone name))))))))

  ;; Pieces are nodes, presses and, for the children of a group, a vector of their pieces.
  (define (node order fields) (list (finish (acons 'order order fields))))

  (define (fill options name parent press? blocks?)
    (let ((paint (box-paint options)))
      (node -1
        `((key . ,(string-append name "/fill")) ,@parent (kind . "rect") ,@paint
          ,@(if (or press? (assq-ref options 'hover))
                (states `(hover . ((color . ,(match (assq-ref options 'hover)
                                               (#f (if (assq-ref options 'fill)
                                                       (tone-mix (assq-ref paint 'color) (tone 'text) 0.10)
                                                       (veil 0.06)))
                                               (name (tone name))))))
                        (focus-state options))
                (states (focus-state options)))
          ,@(if blocks? '((input . #t)) '())
          ,@(match (ease options) (() '()) (color `((transitions . ,color))))
          (layout . ((position . "absolute") (left . 0) (top . 0) (right . 0) (bottom . 0)))))))

  (define (paint-group tree parent)
    (let* ((key (tree-key tree)) (options (tree-options tree)) (children (tree-children tree))
           (name (node-key key)) (press? (assq-ref options 'press)) (input? (assq-ref options 'input))
           (overlay? (eq? 'overlay (tree-type tree))) (here `((parent . ,name))))
      (append
        (if (or press? input?) (list (cons name key)) '())
        ;; Level with text, so that a host's frame around the whole view stays above it.
        (node (if overlay? 1 0)
          `((key . ,name) ,@parent (kind . "group")
            ,@(cond (press? '((input . #t) (input_role . "button"))) (input? '((input . #t))) (else '()))
            ,@(if (and (or press? input?) (assq-ref options 'autofocus)) '((autofocus . #t)) '())
            ,@(match (and input? (assq-ref options 'capture))
                (#f '())
                (keys `((capture_keys . ,(list->vector keys)))))
            ,@(match (and (or press? input?) (assq-ref options 'tip))
                (#f '())
                (tip `((tooltip . ((text . ,tip) (color . ,(tone 'text)) (background . ,(tone 'background)) (radius . 8)
                                   (border . ((width . 1) (color . ,(tone 'tip-edge))))
                                   (font_size . ,(theme-font-size 'smaller)))))))
            ,@(motion options)
            (children . ,(list->vector (filter-map (lambda (child)
                                                     (and (in-flow? child) (node-key (tree-key child))))
                                                   children)))
            (layout . ((direction . ,(if (eq? 'row (tree-type tree)) "row" "column"))
                       ,@(if (eq? 'scroll (tree-type tree)) '((overflow . "scroll")) '())
                       ,@(if overlay? '((position . "absolute") (left . 0) (top . 0) (right . 0) (bottom . 0)) '())
                       ,@(flex options)))))
        (if (or press? overlay? (any (lambda (option) (assq-ref options option)) '(fill border focus hover)))
            (fill options name here press? overlay?)
            '())
        (list (list->vector (map (lambda (child) (paint child here)) children))))))

  (define (paint-text key options text parent)
    (node 1
      `((key . ,(node-key key)) ,@parent (kind . "text") (text . ,text)
        (font_size . ,(match (or (assq-ref options 'size) 'normal)
                        ((? symbol? name) (theme-font-size name))
                        (size size)))
        (color . ,(tone (or (assq-ref options 'tone) 'text)))
        (overflow . ,(or (assq-ref options 'overflow) "ellipsis"))
        ,@(states (focus-state options))
        ,@(motion options #:eased? #t)
        ,@(match (assq-ref options 'weight) (#f '()) (weight `((font_weight . ,weight))))
        ,@(match (assq-ref options 'family) (#f '()) (family `((font_family . ,family))))
        ,@(match (assq-ref options 'spacing) (#f '()) (spacing `((letter_spacing . ,spacing))))
        (layout . ,(flex options)))))

  (define (paint-icon key options name parent)
    (let ((glyph (theme-icon name (assq-ref options 'filled))))
      (paint-text key
                  (append (if glyph `((family . ,(cdr glyph))) '()) `((shrink . 0) (overflow . "clip"))
                          (if (assq 'size options) '() '((size . 18))) options)
                  (if glyph (car glyph) "") parent)))

  ;; Fields without a key or a parent get one here.
  (define* (paint-nodes key options nodes parent #:optional (style '()))
    (let* ((name (node-key key))
           (nodes (map (lambda (node index)
                         (let ((node (if (assq 'key node) node
                                         (acons 'key (string-append name "/" (number->string index)) node))))
                           (if (assq 'parent node) node (acons 'parent name node))))
                       nodes (iota (length nodes))))
           (flows? (lambda (node)
                     (and (equal? name (assq-ref node 'parent))
                          (and=> (assq-ref node 'layout)
                                 (lambda (layout) (not (equal? "absolute" (assq-ref layout 'position)))))))))
      (append (node 0 `((key . ,name) ,@parent (kind . "group") ,@(motion options)
                        (children . ,(list->vector (map (lambda (node) (assq-ref node 'key)) (filter flows? nodes))))
                        (layout . (,@style ,@(flex options)))))
              nodes)))

  (define (paint-native key options fields parent)
    (define (given? name) (assq name fields))
    (list (finish
           (append `((key . ,(node-key key)) ,@parent (layout . ,(flex options)))
                   (if (given? 'order) '() '((order . 1)))
                   (cond ((assq-ref options 'tone) => (lambda (name) `((color . ,(tone name)))))
                         ((and (not (given? 'color)) (equal? "document" (assq-ref fields 'kind)))
                          `((color . ,(tone 'text))))
                         (else '()))
                   (if (and (equal? "document" (assq-ref fields 'kind)) (not (given? 'palette)))
                       `((palette . ((muted . ,(tone 'text-muted)) (link . ,(tone 'primary))
                                     (accent . ,(tone 'accent)) (code . ,(tone 'accent)))))
                       '())
                   (motion options #:eased? #t)
                   (remove (lambda (field) (memq (car field) '(key parent layout))) fields)))))
  (define (paint-box key options parent)
    (node 0
      `((key . ,(node-key key)) ,@parent
        ,@(motion options #:eased? #t #:sized? #t)
        ,@(if (or (assq-ref options 'fill) (assq-ref options 'border))
              `((kind . "rect") ,@(box-paint options))
              '((kind . "group") (children . #())))
        (layout . ,(flex options)))))

  (define (paint tree parent)
    (match tree
      (('text key options text) (paint-text key options text parent))
      (('box key options) (paint-box key options parent))
      (('icon key options name) (paint-icon key options name parent))
      (('native key options fields) (paint-native key options fields parent))
      (('embed key options nodes) (paint-nodes key options nodes parent))
      (('part key options name)
       (paint-nodes key options ((theme-part name) (tone (or (assq-ref options 'tone) 'primary)) still?) parent
                    '((direction . "row") (align . "center"))))
      ((_ key . _)
       (let ((old (hash-ref groups key)))
         (if (and old (eq? tree (car old)) (equal? parent (cadr old)))
             (cddr old)
             (let ((pieces (paint-group tree parent)))
               (set! missed? #t)
               (hash-set! groups key (cons* tree parent pieces))
               pieces))))))

  (define (flatten pieces)
    (define nodes '())
    (define presses '())
    (let loop ((pieces pieces))
      (for-each (lambda (piece)
                  (cond ((vector? piece) (for-each loop (vector->list piece)))
                        ((string? (car piece)) (set! presses (cons piece presses)))
                        (else (set! nodes (cons piece nodes)))))
                pieces))
    (make-painting (reverse nodes) (reverse presses)))

  (define (prune! tree)
    (let ((live (make-hash-table)))
      (let loop ((tree tree))
        (hash-set! live (tree-key tree) #t)
        (unless (leaf-type? (tree-type tree)) (for-each loop (tree-children tree))))
      (for-each (lambda (table)
                  (for-each (lambda (key) (unless (hash-ref live key) (hash-remove! table key)))
                            (hash-map->list (lambda (key _) key) table)))
                (list groups names))))

  (let ((context (list context name still? (theme-revision))))
    (unless (equal? context (painter-context painter))
      (hash-clear! groups)
      (hash-clear! tones)
      (set-painter-context! painter context)))
  (let* ((tree (share tree (painter-tree painter))) (pieces (paint tree '())))
    (when missed? (prune! tree))
    (set-painter-tree! painter tree)
    (flatten pieces)))

;;; Trees from another process

(define* (check-tree tree #:key (key "view") (most-nodes 600) (most-text 4096))
  "TREE, if it is one that `expand-view' could have returned for KEY within the limits."
  (define count 0)
  (define seen (make-hash-table))
  (define (refuse why . what) (error (string-append "Refused view: " why) what))
  (define (color? v)
    (or (symbol? v)
        (match v (#((? symbol?) (? real? opacity)) (<= 0 opacity 1)) (_ #f))
        (and (vector? v) (= 4 (vector-length v))
             (every (lambda (c) (and (real? c) (<= 0 c 1))) (vector->list v)))))
  (define (size? v) (and (real? v) (<= 0 v 16384)))
  (define (edges? v) (and (vector? v) (= 4 (vector-length v)) (every size? (vector->list v))))
  (define (valid? name v)
    (case name
      ((fill border hover focus) (or (not v) (color? v)))
      ((tone) (color? v))
      ((gap) (or (symbol? v) (size? v)))
      ((pad) (or (symbol? v) (size? v) (edges? v)))
      ((radius grow shrink) (size? v))
      ((lift) (or (not v) (and (real? v) (<= 0 v 16))))
      ((at) (or (not v) (match v (#(x y) (and (size? x) (size? y))) (_ #f))))
      ((glide ease enter leave) (or (not v) (and (real? v) (<= 0 v 2000))))
      ((size) (or (symbol? v) (and (real? v) (<= 1 v 256))))
      ((weight) (or (not v) (and (exact-integer? v) (<= 100 v 900))))
      ((family) (or (not v) (and (string? v) (<= 1 (string-length v) 128))))
      ((spacing) (or (not v) (and (real? v) (<= 0 v 32))))
      ((filled) (boolean? v))
      ((align self) (member v '("start" "center" "end" "stretch")))
      ((justify) (member v '("start" "center" "end" "between" "around")))
      ((overflow) (member v '("clip" "wrap" "ellipsis")))
      ((wrap) (boolean? v))
      ((press) (eq? v #t))
      ;; A press is all that can go back to the process that made the tree, and a tip would show
      ;; outside the place the host gave it.
      ((input tip autofocus capture) #f)
      (else (or (size? v) (equal? v "auto")
                (and (string? v) (<= (string-length v) 8) (string-suffix? "%" v)
                     (size? (string->number (string-drop-right v 1))))))))
  (define (check-options! group options)
    (unless (list? options) (refuse "options" options))
    (fold (lambda (option seen)
            (match option
              (((? symbol? name) . value)
               (unless (and (not (eq? name 'key)) (option-allowed? group name) (not (memq name seen))
                            (valid? name value))
                 (refuse "option" name value))
               (cons name seen))
              (_ (refuse "option" option))))
          '() options))
  (let loop ((tree tree) (parent #f) (depth 0))
    (set! count (+ count 1))
    (when (> count most-nodes) (refuse "too many nodes"))
    (when (> depth 48) (refuse "too deep"))
    (match tree
      (((? symbol? type) (? string? node-key) options children ...)
       (unless (and (<= (string-length node-key) 4096)
                    (if parent (string-prefix? (string-append parent "/") node-key) (equal? key node-key))
                    (not (string-suffix? "/fill" node-key)) (not (string-contains node-key "/#"))
                    (not (hash-ref seen node-key)))
         (refuse "key" node-key))
       (hash-set! seen node-key #t)
       (case type
         ((row column scroll overlay)
          (when (and (eq? type 'overlay) (not parent)) (refuse "an overlay with nothing beneath"))
          (check-options! 'container options)
          (for-each (lambda (child) (loop child node-key (+ depth 1))) children))
         ((box)
          (check-options! 'box options)
          (unless (null? children) (refuse "box with children")))
         ((text)
          (check-options! 'text options)
          (match children
            (((? string? text)) (when (> (string-length text) most-text) (refuse "text too long")))
            (_ (refuse "text"))))
         ((icon part)
          (check-options! type options)
          (match children
            (((? string? name)) (when (> (string-length name) 64) (refuse "name too long")))
            (_ (refuse "name"))))
         (else (refuse "type" type))))
      (_ (refuse "node" tree))))
  tree)

;;; Both halves, for a host that runs its own components

(define-record-type <rendering> (make-rendering painting expansion) rendering?
  (painting rendering-painting) (expansion rendering-expansion))
(define (rendering-nodes rendering) (painting-nodes (rendering-painting rendering)))
(define (rendering-sources rendering) (expansion-sources (rendering-expansion rendering)))
(define (by-node actions rendering)
  (let ((table (make-hash-table)))
    (for-each (match-lambda ((key . action) (hash-set! table key action))) actions)
    (filter-map (match-lambda ((name . key) (and=> (hash-ref table key) (lambda (action) (cons name action)))))
                (painting-presses (rendering-painting rendering)))))
(define (rendering-actions rendering)
  "(NODE-KEY . ACTION) for each node that can be pressed."
  (by-node (expansion-actions (rendering-expansion rendering)) rendering))
(define (rendering-inputs rendering)
  "(NODE-KEY . ACTION) for each node that takes other events."
  (by-node (expansion-inputs (rendering-expansion rendering)) rendering))

(define* (render-view view #:key (key "view") (store (make-view-store)) (painter (make-painter)) context
                      still? (finish identity))
  (let ((expansion (expand-view view #:key key #:store store)))
    (make-rendering (paint-tree (expansion-tree expansion) #:painter painter #:context context #:still? still?
                                #:finish finish)
                    expansion)))
