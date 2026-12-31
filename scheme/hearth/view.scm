(define-module (hearth view)
  #:use-module (hearth theme)
  #:use-module (ice-9 match)
  #:use-module (rnrs bytevectors)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:export (row column scroll text dot divider spacer button each
            define-component define-element with-state
            view? make-view make-view-store render-view verify-views forget-drawings!
            current-tones tone tone-mix
            rendering-nodes rendering-actions rendering-sources)
  ;; What the exported macros expand to.
  #:export (runtime-element make-component register-component! state-cell cell-ref cell-set! with-key))

;; A view is plain data: what it is (an element name or a component), where it was written, its
;; options, and its children or, for a component, its arguments. Equal views draw alike.
(define-record-type <view>
  (make-view type source options children) view?
  (type view-type) (source view-source) (options view-options) (children view-children))

(define-record-type <component>
  (make-component name body) component?
  (name component-name) (body component-body))

;;; Local state

(define-record-type <cell> (make-cell value version) cell?
  (value cell-value set-cell-value!) (version cell-version set-cell-version!))

;; One place a component is drawn. PIECES is its output, latest first: <piece>s and the
;; instances inside it. Its output depends on VIEW, PARENT, the READS and the store's context.
(define-record-type <instance>
  (make-instance id name view parent cells reads pieces seen checked clean?) instance?
  (id instance-id)                                 ; (DEPTH . KEY)
  (name instance-name) (view instance-view set-instance-view!) (parent instance-parent)
  (cells instance-cells set-instance-cells!)       ; (NAME . CELL)
  (reads instance-reads set-instance-reads!)       ; (CELL . VERSION)
  (pieces instance-pieces set-instance-pieces!)
  (seen instance-seen set-instance-seen!)          ; the last render that drew it
  (checked instance-checked set-instance-checked!) ; the last render that asked whether it is
  (clean? instance-clean? set-instance-clean!))    ; clean, and the answer

(define-record-type <piece> (make-piece node action component source) piece?
  (node piece-node) (action piece-action) (component piece-component) (source piece-source))

(define-record-type <store>
  (%make-store instances names tones context serial) store?
  (instances store-instances) (names store-names) (tones store-tones)
  (context store-context set-store-context!) (serial store-serial set-store-serial!))
(define (make-view-store)
  (%make-store (make-hash-table) (make-hash-table) (make-hash-table) #f 0))

(define current-store (make-parameter #f))
;; The instance whose body is running, and its predecessor in the last render, or #f.
(define current-instance (make-parameter #f))
(define current-previous (make-parameter #f))

(define (state-cell name init)
  (let ((instance (current-instance)) (previous (current-previous)))
    (unless instance (error "with-state is only available in a component" name))
    (when (assq name (instance-cells instance)) (error "A component declares this state twice" name))
    (let ((cell (or (and previous (assq-ref (instance-cells previous) name)) (make-cell (init) 0))))
      (set-instance-cells! instance (acons name cell (instance-cells instance)))
      cell)))

;; Whoever reads a cell while drawing depends on it, even when another component owns it.
(define (cell-ref cell)
  (let ((instance (current-instance)))
    (when (and instance (not (assq cell (instance-reads instance))))
      (set-instance-reads! instance (acons cell (cell-version cell) (instance-reads instance)))))
  (cell-value cell))

(define (cell-set! cell value)
  (when (current-store) (error "State cannot change while views are drawn"))
  (set-cell-value! cell value)
  (set-cell-version! cell (+ 1 (cell-version cell))))

;; NAME reads as a variable and `set!' keeps its value for the next render of this instance.
(define-syntax with-state
  (syntax-rules ()
    ((_ () body ...) (let () body ...))
    ((_ ((name init) more ...) body ...)
     (let ((cell (state-cell 'name (lambda () init))))
       (let-syntax ((name (identifier-syntax
                            (id (cell-ref cell))
                            ((set! id value) (cell-set! cell value)))))
         (with-state (more ...) body ...))))))

;;; Colours

(define current-tones (make-parameter theme-color))

;; Colours are fixed for one context, so a store converts each only once.
(define-syntax-rule (once-per-context key value)
  (let ((store (current-store)))
    (if store
        (or (hash-ref (store-tones store) key)
            (let ((new value)) (hash-set! (store-tones store) key new) new))
        value)))

(define (tone name) (if (vector? name) name (once-per-context name ((current-tones) name))))

(define (tone-mix from to amount)
  "FROM moved AMOUNT of the way to TO, judged by eye rather than in linear light."
  (define (channel i)
    (expt (+ (* (- 1 amount) (expt (vector-ref from i) (/ 2.2)))
             (* amount (expt (vector-ref to i) (/ 2.2))))
          2.2))
  (vector (channel 0) (channel 1) (channel 2) (vector-ref from 3)))

(define (hover-tone color)
  (once-per-context (cons 'hover color) (tone-mix color (tone 'text) 0.10)))

;;; Elements

(eval-when (expand load eval)
  ;; (OPTION . FIELD) for the options that are fields of `layout'.
  (define flex-options
    '((align . align) (self . self) (justify . justify) (wrap . wrap) (grow . grow)
      (shrink . shrink) (basis . basis) (width . width) (height . height)
      (min-width . min_width) (min-height . min_height)
      (max-width . max_width) (max-height . max_height)))
  (define box-options '(key fill radius border))
  (define option-groups
    `((flex key)
      (box ,@box-options)
      (container gap pad hover press ,@box-options)
      (text key tone size face overflow)))
  (define (option-allowed? group name)
    (or (assq name flex-options) (memq name (assq-ref option-groups group))))

  ;; Splits a use of an element while it is expanded, so that a wrong option never runs.
  (define (split-form form group arguments)
    (let loop ((rest arguments) (options '()) (children '()))
      (syntax-case rest ()
        (() (values (reverse options) (reverse children)))
        ((name . rest)
         (keyword? (syntax->datum #'name))
         (let ((option (keyword->symbol (syntax->datum #'name))))
           (unless (option-allowed? group option)
             (syntax-violation #f "unknown view option" form #'name))
           (when (assq option options) (syntax-violation #f "view option given twice" form #'name))
           (syntax-case #'rest ()
             ((value . rest) (loop #'rest (acons option #'value options) children))
             (_ (syntax-violation #f "view option has no value" form #'name)))))
        ((child . rest) (loop #'rest options (cons #'child children))))))

  (define (place-of form) (datum->syntax (syntax-case form () ((id . _) #'id)) (syntax-source form)))

  (define (expand-element form group construct)
    (syntax-case form ()
      ((_ . arguments)
       (call-with-values (lambda () (split-form form group #'arguments))
         (lambda (options children)
           (with-syntax ((construct construct) (source (place-of form)) ((child ...) children)
                         ((name ...) (map (lambda (option) (datum->syntax construct (car option))) options))
                         ((value ...) (map cdr options)))
             #'(construct 'source (list (cons 'name value) ...) (list child ...))))))
      (id (identifier? #'id)
       (with-syntax ((construct construct) (group (datum->syntax construct group)))
         #'(runtime-element 'group construct)))))

  (define (component-keywords parameters)
    "The keywords PARAMETERS accept, or #f when any may be given."
    (let loop ((rest (let find ((p parameters))
                       (cond ((not (pair? p)) #f) ((eq? #:key (car p)) (cdr p)) (else (find (cdr p))))))
               (names '()))
      (cond ((not rest) #f)
            ((or (not (pair? rest)) (eq? #:rest (car rest))) names)
            ((eq? #:allow-other-keys (car rest)) #f)
            (else
             (loop (cdr rest)
                   (cons (match (car rest)
                           ((_ _ keyword) keyword)
                           ((name . _) (symbol->keyword name))
                           (name (symbol->keyword name)))
                         names))))))

  (define (expand-component form keywords component)
    (syntax-case form ()
      ((_ argument ...)
       (begin
         (when keywords
           (for-each (lambda (a)
                       (let ((datum (syntax->datum a)))
                         (when (and (keyword? datum) (not (memq datum keywords)))
                           (syntax-violation #f "unknown component keyword" form a))))
                     #'(argument ...)))
         (with-syntax ((component component) (source (place-of form)))
           #'(make-view component 'source '() (list argument ...)))))
      (id (identifier? #'id)
       (with-syntax ((component component))
         #'(lambda arguments (make-view component #f '() arguments)))))))

;; For options only known at run time, as in (apply row options).
(define (runtime-element group construct)
  (lambda arguments
    (let loop ((rest arguments) (options '()) (children '()))
      (match rest
        (() (construct #f (reverse options) (reverse children)))
        (((? keyword? keyword) value . rest)
         (let ((name (keyword->symbol keyword)))
           (unless (option-allowed? group name) (error "Unknown view option" name))
           (when (assq name options) (error "View option given twice" name))
           (loop rest (acons name value options) children)))
        (((? keyword? keyword)) (error "View option has no value" keyword))
        ((child . rest) (loop rest options (cons child children)))))))

;; NAME takes the options of GROUP (`flex', `box', `container' or `text') and any children, and is
;; drawn as the view (CONSTRUCT SOURCE OPTIONS CHILDREN) returns.
(define-syntax-rule (define-element name group construct)
  (define-syntax name (lambda (form) (expand-element form 'group #'construct))))

(define-syntax-rule (define-primitive name group constructor type)
  (begin
    (define (constructor source options children) (make-view 'type source options children))
    (define-element name group constructor)))
(define-primitive row container make-row row)
(define-primitive column container make-column column)
(define-primitive scroll container make-scroll scroll)
(define-primitive text text make-text text)

(define (make-box source options) (make-view 'box source options '()))
(define (make-dot source options children)
  (match children
    ((tone . size)
     (let ((size (if (pair? size) (car size) 8)))
       (make-box source (append options `((fill . ,tone) (width . ,size) (height . ,size)
                                          (radius . ,(/ size 2)) (shrink . 0))))))))
(define-element dot flex make-dot)
(define (make-divider source options children)
  (make-box source (append options `((fill . ,(if (pair? children) (car children) 'hairline))
                                     (height . 1) (shrink . 0)))))
(define-element divider flex make-divider)
(define (make-spacer source options _) (make-box source (append options '((grow . 1)))))
(define-element spacer flex make-spacer)

(define (label-tone fill)
  (case fill ((primary) 'on-primary) ((danger) 'on-danger) (else 'text)))
(define (make-button source options children)
  (let ((options (append options '((fill . surface-raised) (radius . 7) (pad . #(4 10 4 10))
                                   (align . "center") (justify . "center") (shrink . 0)))))
    (make-row source options
              (list (make-text source `((tone . ,(label-tone (assq-ref options 'fill)))) children)))))
(define-element button container make-button)

;; One view per item, each keeping its identity and state when the others move.
(define-syntax each
  (syntax-rules ()
    ((_ (item items #:key key) body)
     (map (lambda (item) (with-key key body)) items))))

(define (with-key key view)
  (and (view? view)
       (make-view (view-type view) (view-source view)
                  (acons 'key key (view-options view)) (view-children view))))

;;; Components

(define definitions 0)
(define (register-component! name body)
  (set! definitions (+ 1 definitions))
  (make-component name body))

(define (forget-drawings!)
  "Draw everything afresh at the next render. Call it after redefining a procedure that components use."
  (set! definitions (+ 1 definitions)))

;; (define-component (NAME . PARAMETERS) BODY ...) takes PARAMETERS as `lambda*' does. Each use is
;; an instance with its own state. BODY may read only its parameters, state, the theme and
;; constants: it is skipped while those are unchanged.
(define-syntax define-component
  (lambda (form)
    (syntax-case form ()
      ((_ (name . parameters) body ...)
       ;; Guile gives a macro's own top-level names the same mangled name in every use.
       (let ((named (lambda (suffix) (datum->syntax #'name (symbol-append (syntax->datum #'name) suffix)))))
         (with-syntax ((procedure (named '/body)) (component (named '/component))
                       (keywords (datum->syntax #'name (component-keywords (syntax->datum #'parameters)))))
           #'(begin
               (define* (procedure . parameters) body ...)
               (define component (register-component! 'name procedure))
               (define-syntax name (lambda (form) (expand-component form 'keywords #'component))))))))))

;;; Rendering

(define (space value) (if (symbol? value) (theme-spacing value) value))

(define (flex view)
  (let ((options (view-options view)))
    (define (field option name convert)
      (match (assq option options) (#f '()) ((_ . value) (list (cons name (convert value))))))
    (append (field 'gap 'gap space) (field 'pad 'padding space)
            (append-map (match-lambda ((option . name) (field option name identity))) flex-options))))

(define key-limit 96)
;; The renderer takes keys of at most 128 bytes. A longer path gets a number of its own, so two
;; paths never share a key; "#" starts no path segment.
(define (child-key parent part)
  (let ((key (string-append parent "/" part)))
    (if (<= (bytevector-length (string->utf8 key)) key-limit)
        key
        (let ((names (store-names (current-store))))
          (or (hash-ref names key)
              (let ((short (string-append (substring parent 0 (or (string-index parent (char-set #\/ #\#))
                                                                  (string-length parent)))
                                          "#" (number->string (hash-count (const #t) names)))))
                (hash-set! names key short)
                short))))))

(define (part->string value) (if (string? value) value (object->string value display)))

;; An item's own key as one path segment, which no position or other item can equal.
(define (key-segment value)
  (let ((text (part->string value)))
    (if (string-index text (char-set #\~ #\/))
        (string-concatenate
          (cons "=" (map (lambda (c) (case c ((#\~) "~0") ((#\/) "~1") (else (string c)))) (string->list text))))
        (string-append "=" text))))

;; The rest list of a `lambda*' that also takes keywords still holds them.
(define (without-keywords children)
  (match children
    (() '())
    (((? keyword?) _ . rest) (without-keywords rest))
    ((child . rest) (cons child (without-keywords rest)))))

(define (place children key)
  "CHILDREN as (KEY . VIEW). A child keeps its position's key whether or not its siblings are drawn."
  (let loop ((children children) (index 0) (placed '()))
    (match children
      (() (reverse placed))
      ((child . rest)
       (loop rest (+ index 1)
             (cond ((view? child)
                    (let ((own (assq 'key (view-options child))))
                      (acons (child-key key (if own (key-segment (cdr own)) (number->string index))) child placed)))
                   ((pair? child)
                    (append-reverse (place (without-keywords child) (child-key key (number->string index))) placed))
                   ((or (not child) (null? child) (unspecified? child)) placed)
                   (else (error "Not a view" child))))))))

(define (check-distinct! children)
  (when (any (match-lambda ((_ . view) (assq 'key (view-options view)))) children)
    (let ((seen (make-hash-table)))
      (for-each (match-lambda
                  ((key . view)
                   (when (hash-ref seen key)
                     (error "Two items share a key" (assq-ref (view-options view) 'key) (view-source view)))
                   (hash-set! seen key #t)))
                children))))

;; When set, a component that would be skipped is drawn anyway and must give the same result,
;; which catches a body that reads something it may not.
(define verify-views (make-parameter #f))

(define-record-type <rendering> (make-rendering pieces) rendering?
  (pieces rendering-pieces)) ; the root first

(define (flatten pieces)
  (let loop ((pieces pieces) (out '()))
    (match pieces
      (() out)
      ((piece . rest)
       (loop rest (if (instance? piece) (loop (instance-pieces piece) out) (cons piece out)))))))

(define (rendering-nodes drawn) (map piece-node (rendering-pieces drawn)))
(define (rendering-actions drawn)
  "(KEY . ACTION) for each node of DRAWN that takes a press."
  (filter-map (lambda (piece) (and (piece-action piece)
                                   (cons (assq-ref (piece-node piece) 'key) (piece-action piece))))
              (rendering-pieces drawn)))
(define (rendering-sources drawn)
  "(KEY COMPONENT . SOURCE) for each node of DRAWN: the component and form that drew it."
  (map (lambda (piece) (cons* (assq-ref (piece-node piece) 'key) (piece-component piece) (piece-source piece)))
       (rendering-pieces drawn)))

(define (same-output? a b)
  (define (comparable piece)
    (let ((action (piece-action piece)))
      (list (piece-node piece) (if (procedure? action) 'procedure action))))
  (equal? (map comparable (flatten (instance-pieces a))) (map comparable (flatten (instance-pieces b)))))

(define* (render-view view #:key (key "view") (store (make-view-store)) context
                      (finish (lambda (order node) (acons 'order order node))))
  "Draw VIEW under KEY, whose nodes all start there. STORE keeps component state and drawings
between renders. FINISH turns a painting order and a node into the node to keep; whatever it or
`current-tones' depends on belongs in CONTEXT, since only a changed CONTEXT redraws everything."
  (define serial (+ 1 (store-serial store)))
  (define missed? #f)

  ;; Drawing procedures take the pieces so far, latest first, and return them with their own.
  (define (emit order node action component view pieces)
    (cons (make-piece (finish order node) action component (view-source view)) pieces))

  (define (body-clean? instance)
    (and (instance-view instance)
         (every (match-lambda ((cell . version) (eqv? version (cell-version cell)))) (instance-reads instance))))

  (define (clean? instance)
    (unless (eqv? serial (instance-checked instance))
      (set-instance-checked! instance serial)
      (set-instance-clean! instance
        (and (body-clean? instance)
             (every (lambda (piece) (or (piece? piece) (clean? piece))) (instance-pieces instance)))))
    (instance-clean? instance))

  (define (keep! instance)
    (set-instance-seen! instance serial)
    (for-each (lambda (piece) (when (instance? piece) (keep! piece))) (instance-pieces instance)))

  (define (store! instance)
    (hash-set! (store-instances store) (instance-id instance) instance)
    instance)

  ;; INSTANCE with only the changed components inside it drawn again: its own pieces hold nothing
  ;; of theirs but their keys, which stay.
  (define (refresh instance)
    (store!
      (make-instance (instance-id instance) (instance-name instance) (instance-view instance)
                     (instance-parent instance) (instance-cells instance) (instance-reads instance)
                     (map (lambda (piece)
                            (if (piece? piece) piece
                                (match (instance-id piece)
                                  ((depth . key) (draw-component (instance-view piece) key (instance-parent piece) depth)))))
                          (instance-pieces instance))
                     serial serial #t)))

  ;; DEPTH tells apart components that share a key because one returned the other.
  (define (draw-component view key parent depth)
    (let* ((component (view-type view)) (name (component-name component)) (id (cons depth key))
           (found (hash-ref (store-instances store) id))
           (previous (and found (eq? name (instance-name found)) found))
           (same-body? (and previous (equal? parent (instance-parent previous))
                            (equal? view (instance-view previous)) (body-clean? previous)))
           (reusable? (and same-body? (clean? previous))))
      (cond
        ((and reusable? (not (verify-views))) (keep! previous) previous)
        ((and same-body? (not (verify-views))) (set! missed? #t) (refresh previous))
        (else
         (let ((instance (make-instance id name view parent '() '() '() serial serial #t)))
           (set! missed? #t)
           (let ((body (parameterize ((current-instance instance) (current-previous previous))
                         (apply (component-body component) (view-children view)))))
             (unless (view? body) (error "A component must return one view" name body))
             (set-instance-pieces! instance (draw body key parent name (+ depth 1) '())))
           (when (and reusable? (not (same-output? previous instance)))
             (error "A component reads something it was not given" name (view-source view)))
           (store! instance))))))

  (define (box-paint options)
    `((color . ,(tone (or (assq-ref options 'fill) 'surface)))
      (radius . ,(or (assq-ref options 'radius) 0))
      ,@(match (assq-ref options 'border)
          (#f '())
          (name `((border . ,(vector 1 (tone name))))))))

  (define (draw-group view key parent component direction pieces)
    (let* ((options (view-options view)) (press (assq-ref options 'press))
           (children (place (view-children view) key))
           (group `((key . ,key) ,@parent (kind . "group")
                    ,@(if press '((input . #t) (input_role . "button")) '())
                    (children . ,(list->vector (map car children)))
                    (layout . ((direction . ,direction)
                               ,@(if (eq? 'scroll (view-type view)) '((overflow . "scroll")) '())
                               ,@(flex view)))))
           (parent `((parent . ,key))))
      (check-distinct! children)
      (fold (match-lambda* (((key . child) pieces) (draw child key parent component 0 pieces)))
            (let ((pieces (emit 0 group press component view pieces)))
              (if (or press (assq-ref options 'fill))
                  (let ((paint (box-paint options)))
                    (emit -1 `((key . ,(string-append key "/fill")) ,@parent (kind . "rect") ,@paint
                               ,@(if press
                                     `((states . ((hover . ((color . ,(match (assq-ref options 'hover)
                                                                        (#f (hover-tone (assq-ref paint 'color)))
                                                                        (name (tone name)))))))))
                                     '())
                               (layout . ((position . "absolute") (left . 0) (top . 0) (right . 0) (bottom . 0))))
                          #f component view pieces))
                  pieces))
            children)))

  (define (draw-box view key parent component pieces)
    (let ((options (view-options view)))
      (emit 0 `((key . ,key) ,@parent
                ,@(if (assq-ref options 'fill)
                      `((kind . "rect") ,@(box-paint options))
                      '((kind . "group") (children . #())))
                (layout . ,(flex view)))
            #f component view pieces)))

  (define (draw-text view key parent component pieces)
    (let ((options (view-options view)))
      (emit 1 `((key . ,key) ,@parent (kind . "text")
                (text . ,(string-concatenate (map part->string (view-children view))))
                (font_size . ,(match (or (assq-ref options 'size) 'normal)
                                ((? symbol? name) (theme-font-size name))
                                (size size)))
                (color . ,(tone (or (assq-ref options 'tone) 'text)))
                (overflow . ,(or (assq-ref options 'overflow) "ellipsis"))
                ,@(or (assq-ref options 'face) '())
                (layout . ,(flex view)))
            #f component view pieces)))

  (define (draw view key parent component depth pieces)
    (match (view-type view)
      ((? component?) (cons (draw-component view key parent depth) pieces))
      ('row (draw-group view key parent component "row" pieces))
      ((or 'column 'scroll) (draw-group view key parent component "column" pieces))
      ('box (draw-box view key parent component pieces))
      ('text (draw-text view key parent component pieces))))

  (when (string-index key (char-set #\/ #\#)) (error "A view's key cannot hold / or #" key))
  (let ((context (list key context (theme-revision) definitions)))
    (unless (equal? context (store-context store))
      (set-store-context! store context)
      (hash-clear! (store-tones store))
      (hash-for-each (lambda (_ instance) (set-instance-view! instance #f)) (store-instances store))))
  (set-store-serial! store serial)
  (let ((pieces (parameterize ((current-store store)) (draw view key '() #f 0 '()))))
    (when missed?
      (for-each (match-lambda
                  ((id . instance)
                   (unless (eqv? serial (instance-seen instance)) (hash-remove! (store-instances store) id))))
                (hash-map->list cons (store-instances store))))
    (make-rendering (flatten pieces))))
