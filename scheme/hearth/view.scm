(define-module (hearth view)
  #:use-module (hearth theme)
  #:use-module (ice-9 match)
  #:use-module (rnrs bytevectors)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:export (row column scroll text dot divider spacer button each
            define-component define-element with-state
            view? make-view-store render-view current-tones tone tone-mix
            rendering-nodes rendering-actions rendering-sources))

;; A view is a description: TYPE, where it was written, its keyword options and its children.
;; A component's only child is the procedure that builds its body.
(define-record-type <view>
  (make-view type source options children) view?
  (type view-type) (source view-source) (options view-options) (children view-children))

(define-record-type <rendering>
  (make-rendering nodes actions sources) rendering?
  (nodes rendering-nodes)       ; keyed nodes, the root first
  (actions rendering-actions)   ; (KEY . ACTION)
  (sources rendering-sources))  ; (KEY COMPONENT . SOURCE), the form that drew each node

;;; Colours

(define current-tones (make-parameter theme-color))
(define (tone name) (if (vector? name) name ((current-tones) name)))

(define (tone-mix from to amount)
  "FROM moved AMOUNT of the way to TO, judged by eye rather than in linear light."
  (define (channel i)
    (expt (+ (* (- 1 amount) (expt (vector-ref from i) (/ 2.2)))
             (* amount (expt (vector-ref to i) (/ 2.2))))
          2.2))
  (vector (channel 0) (channel 1) (channel 2) (vector-ref from 3)))

;;; Local state

(define-record-type <cell> (make-cell value live?) cell?
  (value cell-value set-cell-value!) (live? cell-live? set-cell-live!))

(define make-view-store make-hash-table)
(define current-store (make-parameter #f))
(define current-instance (make-parameter #f))

(define (state-cell name init)
  (unless (current-instance) (error "with-state is only available in a component" name))
  (let* ((id (cons name (current-instance)))
         (cell (or (hash-ref (current-store) id)
                   (let ((new (make-cell (init) #f)))
                     (hash-set! (current-store) id new)
                     new))))
    (when (cell-live? cell) (error "A component declares this state twice" name))
    (set-cell-live! cell #t)
    cell))

;; NAME reads as a variable and `set!` keeps its value for the next render of this instance.
(define-syntax with-state
  (syntax-rules ()
    ((_ () body ...) (let () body ...))
    ((_ ((name init) more ...) body ...)
     (let ((cell (state-cell 'name (lambda () init))))
       (let-syntax ((name (identifier-syntax
                            (id (cell-value cell))
                            ((set! id value) (set-cell-value! cell value)))))
         (with-state (more ...) body ...))))))

;;; Elements

(define (split-options arguments)
  "ARGUMENTS as an alist of their keyword options and a list of the rest."
  (let loop ((rest arguments) (options '()) (children '()))
    (match rest
      (() (values (reverse options) (reverse children)))
      (((? keyword? name) value . rest)
       (loop rest (acons (keyword->symbol name) value options) children))
      (((? keyword? name)) (error "View option has no value" name))
      ((child . rest) (loop rest options (cons child children))))))

(define (element type)
  (lambda (source . arguments)
    (call-with-values (lambda () (split-options arguments))
      (lambda (options children) (make-view type source options children)))))

;; NAME calls PROCEDURE with the place it was written, then its arguments.
(define-syntax define-element
  (syntax-rules ()
    ((_ name procedure)
     (define-syntax name
       (lambda (form)
         (syntax-case form ()
           ((id . arguments)
            (with-syntax ((source (datum->syntax #'id (syntax-source form))))
              #'(procedure 'source . arguments)))
           (id (identifier? #'id) #'(lambda arguments (apply procedure #f arguments)))))))))

(define make-row (element 'row))
(define make-column (element 'column))
(define make-scroll (element 'scroll))
(define make-text (element 'text))
(define make-box (element 'box))
(define-element row make-row)
(define-element column make-column)
(define-element scroll make-scroll)
(define-element text make-text)

(define* (make-dot source tone #:optional (size 8))
  (make-box source #:fill tone #:width size #:height size #:radius (/ size 2) #:shrink 0))
(define-element dot make-dot)

(define* (make-divider source #:optional (tone 'hairline))
  (make-box source #:fill tone #:height 1 #:shrink 0))
(define-element divider make-divider)

(define (make-spacer source) (make-box source #:grow 1))
(define-element spacer make-spacer)

(define (label-tone fill)
  (case fill ((primary) 'on-primary) ((danger) 'on-danger) (else 'text)))

;; Options given here override the defaults, which follow them.
(define (make-button source label . options)
  (let ((given (split-options options)))
    (apply make-row source
           (append options
                   (list #:fill 'surface-raised #:radius 7 #:pad #(4 10 4 10)
                         #:align "center" #:justify "center" #:shrink 0
                         (make-text source label
                                    #:tone (label-tone (or (assq-ref given 'fill) 'surface-raised))))))))
(define-element button make-button)

;; One view per item, each keeping its identity and state when the others move.
(define-syntax each
  (syntax-rules ()
    ((_ (item items #:key key) body)
     (map (lambda (item) (with-key key body)) items))))

(define (with-key key view)
  (and (view? view)
       (make-view (view-type view) (view-source view)
                  (acons 'key key (view-options view)) (view-children view))))

;; (define-component (NAME . PARAMETERS) BODY ...) takes PARAMETERS as `lambda*' does. Each
;; use is an instance with its own state; BODY runs again at every render.
(define-syntax define-component
  (lambda (form)
    (syntax-case form ()
      ((_ (name . parameters) body ...)
       ;; Guile gives a macro's own top-level names the same mangled name in every use.
       (with-syntax ((build (datum->syntax #'name (symbol-append (syntax->datum #'name) '/build))))
         #'(begin
             (define* (build source . parameters)
               (make-view 'component source '((component . name)) (list (lambda () body ...))))
             (define-element name build)))))))

;;; Rendering

(define flex-options
  '((align . align) (self . self) (justify . justify) (wrap . wrap) (grow . grow)
    (shrink . shrink) (basis . basis) (width . width) (height . height)
    (min-width . min_width) (min-height . min_height)
    (max-width . max_width) (max-height . max_height)))
(define paint-options '(key fill radius border hover press tone size face overflow gap pad component))

(define (space value) (if (symbol? value) (theme-spacing value) value))

(define (check-options view)
  (for-each (match-lambda
              ((name . _)
               (unless (or (assq name flex-options) (memq name paint-options))
                 (error "Unknown view option" name (view-type view) (view-source view)))))
            (view-options view)))

(define (flex view)
  (let ((options (view-options view)))
    (append
      (if (assq 'gap options) `((gap . ,(space (assq-ref options 'gap)))) '())
      (if (assq 'pad options) `((padding . ,(space (assq-ref options 'pad)))) '())
      (filter-map (match-lambda
                    ((name . field)
                     (and=> (assq name options) (lambda (option) (cons field (cdr option))))))
                  flex-options))))

;; The renderer takes keys of at most 128 bytes.
(define (child-key parent part)
  (let ((key (string-append parent "/" part)))
    (if (<= (bytevector-length (string->utf8 key)) 96)
        key
        (string-append "#" (number->string (string-hash key) 36)))))

(define (part->string value) (if (string? value) value (object->string value display)))

;; An item's own key as one path segment, which no position or other item can equal.
(define (key-segment value)
  (string-concatenate
    (cons "=" (map (lambda (c) (case c ((#\~) "~0") ((#\/) "~1") (else (string c))))
                   (string->list (part->string value))))))

;; The rest list of a `lambda*' that also takes keywords still holds them.
(define (without-keywords children)
  (match children
    (() '())
    (((? keyword?) _ . rest) (without-keywords rest))
    ((child . rest) (cons child (without-keywords rest)))))

(define (place children key)
  "CHILDREN as (KEY . VIEW). A child keeps its position's key whether or not its siblings are drawn."
  (append-map
    (lambda (child index)
      (cond ((view? child)
             (let ((own (assq-ref (view-options child) 'key)))
               (list (cons (child-key key (if own (key-segment own) (number->string index)))
                           child))))
            ((pair? child) (place (without-keywords child) (child-key key (number->string index))))
            ((or (not child) (null? child) (unspecified? child)) '())
            (else (error "Not a view" child))))
    children (iota (length children))))

(define* (render-view view #:key (key "view") (store (make-view-store)))
  "Draw VIEW under KEY, whose nodes all start there. STORE keeps component state between renders."
  (define nodes '())
  (define actions '())
  (define sources '())
  (define (emit! node component view)
    (set! nodes (cons node nodes))
    (set! sources (cons (cons* (assq-ref node 'key) component (view-source view)) sources)))

  (define (fill! view key component)
    (let* ((options (view-options view)) (color (tone (or (assq-ref options 'fill) 'surface)))
           (hover (or (assq-ref options 'hover) (tone-mix color (tone 'text) 0.10))))
      (emit! `((key . ,(string-append key "/fill")) (parent . ,key) (kind . "rect") (order . -1)
               (color . ,color)
               (radius . ,(or (assq-ref options 'radius) 0))
               ,@(match (assq-ref options 'border)
                   (#f '())
                   (name `((border . ,(vector 1 (tone name))))))
               ,@(if (assq-ref options 'press) `((states . ((hover . ((color . ,(tone hover))))))) '())
               (layout . ((position . "absolute") (left . 0) (top . 0) (right . 0) (bottom . 0))))
             component view)))

  (define (group! view key parent component direction style)
    (let* ((options (view-options view)) (press (assq-ref options 'press))
           (children (place (view-children view) key)))
      (when press (set! actions (acons key press actions)))
      (emit! `((key . ,key) ,@parent (kind . "group") (order . 0)
               ,@(if press '((input . #t) (input_role . "button")) '())
               (children . ,(list->vector (map car children)))
               (layout . ((direction . ,direction) ,@style ,@(flex view))))
             component view)
      (when (or press (assq-ref options 'fill)) (fill! view key component))
      (for-each (match-lambda ((child . view) (draw! view child `((parent . ,key)) component)))
                children)))

  (define (text! view key parent component)
    (let ((options (view-options view)))
      (emit! `((key . ,key) ,@parent (kind . "text") (order . 1)
               (text . ,(string-concatenate (map part->string (view-children view))))
               (font_size . ,(match (or (assq-ref options 'size) 'normal)
                               ((? symbol? name) (theme-font-size name))
                               (size size)))
               (color . ,(tone (or (assq-ref options 'tone) 'text)))
               (overflow . ,(or (assq-ref options 'overflow) "ellipsis"))
               ,@(or (assq-ref options 'face) '())
               (layout . ,(flex view)))
             component view)))

  (define (draw! view key parent component)
    (check-options view)
    (match (view-type view)
      ('row (group! view key parent component "row" '()))
      ((or 'column 'box) (group! view key parent component "column" '()))
      ('scroll (group! view key parent component "column" '((overflow . "scroll"))))
      ('text (text! view key parent component))
      ('component
       (let* ((name (assq-ref (view-options view) 'component)) (build (car (view-children view)))
              (body (parameterize ((current-instance (list name key))) (build))))
         (unless (view? body) (error "A component must return one view" name body))
         (draw! body key parent name)))))

  (hash-for-each (lambda (id cell) (set-cell-live! cell #f)) store)
  (parameterize ((current-store store)) (draw! view key '() #f))
  (for-each (match-lambda ((id . cell) (unless (cell-live? cell) (hash-remove! store id))))
            (hash-map->list cons store))
  (make-rendering (reverse nodes) (reverse actions) (reverse sources)))
