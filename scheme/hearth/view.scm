(define-module (hearth view)
  #:use-module ((hearth pure) #:select (pure-module?))
  #:use-module (hearth view-tree)
  #:use-module (ice-9 match)
  #:use-module (srfi srfi-1)
  #:export (row column scroll overlay text icon part image path document native embed
            dot divider spacer button each tint
            define-component define-unchecked-component with-state))

;; The language components are written in. It exports nothing that draws or changes anything, so
;; that a component module can have all of it; hosts use (hearth view-host).

(eval-when (expand load eval)
  (define (split arguments datum accept? refuse)
    "ARGUMENTS as an alist of options and a list of the rest. DATUM gives an argument's value,
(ACCEPT? NAME) says whether an option exists, and (REFUSE MESSAGE ARGUMENT) does not return."
    (let loop ((rest arguments) (options '()) (others '()))
      (match rest
        (() (values (reverse options) (reverse others)))
        ((argument . rest)
         (if (not (keyword? (datum argument)))
             (loop rest options (cons argument others))
             (let ((name (keyword->symbol (datum argument))))
               (cond ((not (accept? name)) (refuse "unknown view option" argument))
                     ((assq name options) (refuse "view option given twice" argument))
                     ((null? rest) (refuse "view option has no value" argument))
                     (else (loop (cdr rest) (acons name (car rest) options) others)))))))))

  (define (split-form form accept?)
    (syntax-case form ()
      ((_ argument ...)
       (split #'(argument ...) syntax->datum accept?
              (lambda (message argument) (syntax-violation #f message form argument))))))
  (define (split-values arguments accept?)
    (split arguments identity accept? (lambda (message argument) (error message argument))))

  (define (options-form context options)
    (with-syntax (((name ...) (map (lambda (option) (datum->syntax context (car option))) options))
                  ((value ...) (map cdr options)))
      #'(list (cons 'name value) ...)))

  (define (place-of form) (datum->syntax (syntax-case form () ((id . _) #'id)) (syntax-source form)))

  (define (expand-element form group construct)
    (define (accept? name) (option-allowed? group name))
    (syntax-case form ()
      (id (identifier? #'id)
       (with-syntax ((construct construct) (group (datum->syntax construct group)))
         #'(lambda arguments
             (call-with-values (lambda () (split-values arguments (lambda (name) (option-allowed? 'group name))))
               (lambda (options children) (construct #f options children))))))
      (_
       (call-with-values (lambda () (split-form form accept?))
         (lambda (options children)
           (with-syntax ((construct construct) (source (place-of form)) ((child ...) children)
                         (options (options-form construct options)))
             #'(construct 'source options (list child ...))))))))

  (define (parameter-keywords parameters)
    "The names of the keywords PARAMETERS declare."
    (let loop ((rest parameters) (keys? #f) (names '()))
      (match rest
        ((#:rest . _) names)
        ((#:allow-other-keys . _) (error "A component cannot allow other keys" parameters))
        ((#:key . rest) (loop rest #t names))
        ((parameter . rest)
         (loop rest keys?
               (if keys?
                   (cons (match parameter
                           ((_ _ keyword) (keyword->symbol keyword))
                           ((name . _) name)
                           (name name))
                         names)
                   names)))
        (_ names))))

  (define (rest-parameter parameters)
    (match parameters
      ((#:rest name . _) name)
      ((_ . rest) (rest-parameter rest))
      (() #f)
      (name name)))

  ;; A use may also carry flex options, which override those of the view the body returns: how
  ;; something sits among its siblings is up to whoever places it.
  (define (component-option? keywords)
    (lambda (name) (or (memq name keywords) (assq name flex-options))))
  (define (split-own keywords options) (partition (lambda (option) (memq (car option) keywords)) options))

  (define (expand-use form keywords component)
    (syntax-case form ()
      (id (identifier? #'id)
       (with-syntax ((component component) (keywords (datum->syntax component keywords)))
         #'(lambda arguments (use-component component 'keywords arguments))))
      (_
       (call-with-values (lambda () (split-form form (component-option? keywords)))
         (lambda (options positional)
           (call-with-values (lambda () (split-own keywords options))
             (lambda (own flex)
               (with-syntax ((component component) (source (place-of form))
                             (flex (options-form component flex))
                             ((argument ...) positional)
                             (((keyword value) ...)
                              (map (match-lambda
                                     ((name . value) (list (datum->syntax component (symbol->keyword name)) value)))
                                   own)))
                 #'(make-view component 'source flex
                              (append (list argument ...) (list keyword value) ...))))))))))

  (define (expand-definition form checked?)
    (syntax-case form ()
      ((_ (name . parameters) body ...)
       ;; Guile gives a macro's own top-level names the same mangled name in every use.
       (let* ((named (lambda (suffix) (datum->syntax #'name (symbol-append (syntax->datum #'name) suffix))))
              (keywords (parameter-keywords (syntax->datum #'parameters)))
              (rest (rest-parameter (syntax->datum #'parameters)))
              (body (if (and rest (pair? keywords))
                        (with-syntax ((rest (datum->syntax #'name rest)))
                          #'((let ((rest (without-keywords rest))) body ...)))
                        #'(body ...))))
         (when (and checked? (not (pure-module? (current-module))))
           (syntax-violation 'define-component
             "a component needs a #:pure module that uses only (hearth pure), (hearth view) and such modules; see docs/view.md"
             form #'name))
         (with-syntax ((procedure (named '/body)) (component (named '/component))
                       (keywords (datum->syntax #'name keywords)) ((body ...) body)
                       (id (datum->syntax #'name (list (module-name (current-module)) (syntax->datum #'name)))))
           #'(begin
               (define procedure (lambda* parameters body ...))
               (define component (register-component! 'id procedure))
               (define-syntax name (lambda (form) (expand-use form 'keywords #'component))))))))))

;; For options only known at run time, as in (apply panel options).
(define (use-component component keywords arguments)
  (call-with-values (lambda () (split-values arguments (component-option? keywords)))
    (lambda (options positional)
      (call-with-values (lambda () (split-own keywords options))
        (lambda (own flex)
          (make-view component #f flex
                     (append positional
                             (append-map (match-lambda ((name . value) (list (symbol->keyword name) value))) own))))))))

;; (define-component (NAME . PARAMETERS) BODY ...) takes PARAMETERS as `lambda*' does. Each use is
;; an instance with its own state. BODY returns one view, and is skipped while its arguments and
;; the state it read are unchanged; its module can name nothing else that changes.
(define-syntax define-component (lambda (form) (expand-definition form #t)))

;; The same in any module. What BODY reads is then its author's promise; see `verify-views'.
(define-syntax define-unchecked-component (lambda (form) (expand-definition form #f)))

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

;; One view per item, each keeping its identity and state when the others move.
(define-syntax each
  (syntax-rules ()
    ((_ (item items #:key key) body)
     (map (lambda (item) (with-key key body)) items))))

;;; Elements

(define (tint tone opacity)
  "The colour named TONE at OPACITY, 0 to 1."
  (vector tone opacity))

;; NAME takes the options of GROUP and is the view (CONSTRUCT SOURCE OPTIONS CHILDREN) returns.
(define-syntax-rule (define-element name group construct)
  (define-syntax name (lambda (form) (expand-element form 'group #'construct))))

(define (make-row source options children) (make-view 'row source options children))
(define (make-column source options children) (make-view 'column source options children))
(define (make-scroll source options children) (make-view 'scroll source options children))
(define (make-overlay source options children)
  (make-view 'overlay source (append options '((align . "center") (justify . "center"))) children))
(define (make-text source options children) (make-view 'text source options children))
(define-element row container make-row)
(define-element column container make-column)
(define-element scroll container make-scroll)
(define-element overlay container make-overlay)
(define-element text text make-text)

(define (make-box source options defaults) (make-view 'box source (append options defaults) '()))
(define (make-dot source options children)
  (define (box tone size)
    (make-box source options
              `((fill . ,tone) (width . ,size) (height . ,size) (radius . ,(/ size 2)) (shrink . 0))))
  (match children
    ((tone) (box tone 8))
    ((tone size) (box tone size))
    (_ (error "A dot takes a colour and perhaps a size" source))))
(define-element dot flex make-dot)
(define (make-divider source options children)
  (define (box tone) (make-box source options `((fill . ,tone) (height . 1) (shrink . 0))))
  (match children
    (() (box 'surface-raised))
    ((tone) (box tone))
    (_ (error "A divider takes at most a colour" source))))
(define-element divider flex make-divider)
(define (make-spacer source options children)
  (unless (null? children) (error "A spacer takes no children" source))
  (make-box source options '((grow . 1))))
(define-element spacer flex make-spacer)

;; What the theme draws under a name: a glyph of its icon font, or one of its parts.
(define (named-leaf type)
  (lambda (source options children)
    (match children
      (((? string? name)) (make-view type source options children))
      (_ (error "Takes one name" type source)))))
(define make-icon (named-leaf 'icon))
(define make-part (named-leaf 'part))
(define-element icon icon make-icon)
(define-element part part make-part)

;; The way out of this language: one node of the renderer's, given as its FIELDS.
(define (make-native source options children)
  (match children
    ((((? pair? field) ...)) (make-view 'native source options children))
    (_ (error "native takes the fields of one node" source))))
(define-element native native make-native)
(define (native-of source options . fields)
  (make-native source options (list (filter identity fields))))

;; PICTURE is what the renderer takes, such as ((asset . "art/moon.png")).
(define (make-image source options children)
  (match children
    ((picture) (native-of source options '(kind . "image") `(image . ,picture)))
    ((picture opacity)
     (native-of source options '(kind . "image") `(image . ,picture) `(color . ,(vector 1.0 1.0 1.0 opacity))))
    (_ (error "An image takes a picture and perhaps an opacity" source))))
(define-element image native make-image)

;; COMMANDS in a box WIDTH by HEIGHT, filled, or drawn as a line STROKE wide.
(define (make-path source options children)
  (define (shape commands width height . stroke)
    (native-of source (append options `((width . ,width) (height . ,height) (shrink . 0)))
               '(kind . "path") `(bounds . ,(vector 0 0 width height))
               `(path . ((commands . ,(if (vector? commands) commands (list->vector commands)))
                         (fill . ,(null? stroke))
                         ,@(if (null? stroke) '() `((stroke . ((width . ,(car stroke))))))))))
  (apply shape children))
(define-element path native make-path)

(define (make-document source options children)
  (match children
    ((format markup)
     (native-of source options '(kind . "document") `(format . ,format) `(markup . ,markup)))
    (_ (error "A document takes its format and markup" source))))
(define-element document native make-document)

;; Several of the renderer's nodes, which keep the keys they have.
(define (make-embed source options children)
  (match children
    ((nodes) (make-view 'embed source options (list (if (vector? nodes) (vector->list nodes) nodes))))
    (_ (error "embed takes one list of nodes" source))))
(define-element embed flex make-embed)

(define (label-tone fill)
  (case fill ((primary) 'on-primary) ((danger) 'on-danger) (else 'text)))
(define (make-button source options children)
  (let ((options (append options '((fill . surface-raised) (radius . 7) (pad . #(4 10 4 10))
                                   (align . "center") (justify . "center") (shrink . 0)))))
    (make-row source options
              (list (make-text source `((tone . ,(label-tone (assq-ref options 'fill)))) children)))))
(define-element button container make-button)
