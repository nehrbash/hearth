(define-module (hearth pure)
  #:use-module (ice-9 match)
  #:use-module (ice-9 receive)
  #:use-module (srfi srfi-1)
  #:use-module ((srfi srfi-9) #:select ((define-record-type . srfi-9:define-record-type)))
  #:use-module (srfi srfi-11)
  #:use-module (system syntax)
  #:export (pure-module? immutable-record? immutable-record-type!))

;; Scheme without anything that changes, or that can tell one run from another. A module that is
;; `#:pure' and uses only this, (hearth view) and other such modules can define components:
;;
;;   (define-module (my panel) #:pure #:use-module (hearth pure) #:use-module (hearth view))
;;
;; Guile's own `all-pure-bindings' is not enough: it holds a clock, and parameters, which a call
;; can set. Names are therefore listed one by one. This guards against mistakes, not malice.

;; Only a `with-state' variable can be set: a local one that a handler changed would alter what
;; is drawn without leaving a trace.
(define-syntax state-set!
  (lambda (form)
    (syntax-case form ()
      ((_ name value)
       (and (identifier? #'name)
            (eq? 'macro (call-with-values (lambda () (syntax-local-binding #'name)) (lambda (type . _) type))))
       #'(set! name value))
      ((_ name value)
       (syntax-violation 'set! "only a with-state variable can be set in a component module" form #'name)))))

(define immutable-types '())
(define (immutable-record-type! type) (set! immutable-types (cons type immutable-types)))
(define (immutable-record? value) (and (struct? value) (memq (struct-vtable value) immutable-types) #t))

(define-syntax define-record-type
  (lambda (form)
    (syntax-case form ()
      ((_ type constructor predicate (field accessor) ...)
       #'(begin
           (srfi-9:define-record-type type constructor predicate (field accessor) ...)
           (define registered (immutable-record-type! type))))
      (_ (syntax-violation 'define-record-type "records in a component module have no setters" form)))))

(define (format destination . arguments)
  (when destination (error "format can only return a string in a component module" destination))
  (apply simple-format #f arguments))

;; Equal data is reused, so a body must not be able to ask whether two equal values are one.
(define (same-value? a b) (equal? a b))
(define (find-pair key alist) (assoc key alist))
(define (find-value alist key) (assoc-ref alist key))
(define (find-member value items) (member value items))

(module-export! (current-module)
  '((state-set! . set!) (same-value? . eq?) (same-value? . eqv?)
    (find-pair . assq) (find-pair . assv) (find-value . assq-ref) (find-value . assv-ref)
    (find-member . memq) (find-member . memv)))
(module-replace! (current-module) '(define-record-type format))

(module-re-export! (current-module)
  '(;; Syntax
    else => _ ... and begin case case-lambda case-lambda* cond define define* define-values do if
    lambda lambda* λ let let* letrec letrec* or quasiquote quote unless unquote unquote-splicing when while
    let-values let*-values receive match match-lambda match-lambda* match-let match-let*
    define-syntax define-syntax-rule let-syntax letrec-syntax syntax-rules syntax-case syntax quasisyntax
    unsyntax unsyntax-splicing with-syntax identifier? syntax->datum datum->syntax syntax-violation
    identifier-syntax generate-temporaries free-identifier=? bound-identifier=?
    ;; Control
    apply values call-with-values error throw catch compose const identity negate noop
    procedure? thunk? and=> *unspecified* unspecified?
    ;; Equality and booleans
    equal? not boolean? ->bool
    ;; Numbers
    * + - / < <= = > >= 1+ 1- abs acos asin atan ceiling cos denominator even? exact->inexact inexact->exact
    exact-integer? exact? exp expt finite? floor floor/ floor-quotient floor-remainder gcd inexact? inf inf?
    integer? lcm log max min modulo nan nan? negative? number->string number? numerator odd? positive?
    quotient rational? real? remainder round sin sqrt string->number tan truncate zero?
    ash logand logior lognot logxor logtest
    ;; Characters, strings and symbols
    char? char=? char<? char>? char-alphabetic? char-numeric? char-whitespace? char-upcase char-downcase
    char->integer integer->char char-set char-set-contains? char-set:letter char-set:digit char-set:whitespace
    list->string make-string string string->list string->symbol string-any string-every string-append
    string-capitalize string-concatenate string-contains string-contains-ci string-count string-downcase
    string-drop string-drop-right string-filter string-delete string-fold string-for-each string-index string-join
    string-length string-map string-null? string-pad string-pad-right string-prefix? string-ref string-replace
    string-reverse string-rindex string-skip string-split string-suffix? string-take string-take-right
    string-titlecase string-tokenize string-trim string-trim-both string-trim-right string-upcase
    string<? string<=? string=? string>? string>=? string-ci=? string-ci<? string? substring
    symbol->string symbol-append symbol? keyword? keyword->symbol symbol->keyword
    ;; Pairs, lists and vectors
    acons append append-map any assoc assoc-ref car cdr caar cadr cdar cddr caddr
    cdddr cadddr concatenate cons cons* count delete delete-duplicates drop drop-right drop-while every filter
    filter-map find find-tail first second third fourth fifth fold fold-right for-each iota last last-pair
    length list list-copy list-head list-index list-ref list-tabulate list-tail list? make-list map member
    merge null? pair? partition reduce reduce-right remove reverse append-reverse sort stable-sort sorted?
    span break take take-right take-while unfold zip lset-adjoin lset-union lset-intersection lset-difference
    list->vector make-vector vector vector->list vector-copy vector-length vector-ref vector?))

(define pure-names '((hearth pure) (hearth view)))

(define (pure-module? module)
  "Whether everything MODULE can name comes from here, from the view language or from a module like it."
  (let loop ((module module) (seen '()))
    (every (lambda (used)
             (let ((name (module-name used)))
               (or (member name pure-names) (member name seen)
                   (and (not (equal? name '(guile)))
                        (let ((full (resolve-module name #f #:ensure #f)))
                          (and full (pair? (module-uses full)) (loop full (cons name seen))))))))
           (module-uses module))))
