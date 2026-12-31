;; What a component module can and cannot do, and what a host accepts from another process.
(use-modules (hearth view-host) (hearth view-wire) (json) (srfi srfi-1))
(define (check value message) (unless value (error message)))
(define (fails? thunk) (catch #t (lambda () (thunk) #f) (lambda _ #t)))

(define sealed (resolve-module '(sealed-fixture)))
(define (in form) (eval form sealed))

(for-each
  (lambda (form) (check (fails? (lambda () (in form))) (format #f "a component module can do ~s" form)))
  '((get-internal-real-time) (current-time) (gettimeofday) (random 5) (gensym) (getenv "HOME")
    (open-input-file "/etc/passwd") (display 1) (format #t "x") (system "true")
    (let ((x 1)) (set! x 2)) (set! panel 1) (vector-set! (vector 1) 0 2) (set-car! (list 1) 2)
    (append! (list 1) (list 2)) (make-parameter 1) (make-hash-table) (make-variable 1)
    (@ (guile) system) (@@ (guile) system) (use-modules (guile)) (eval 1 1) (current-module)
    (object->string car) (define-record-type <q> (make-q a) q? (a q-a set-q-a!))
    (render-view (page)) (cell-set! 1 2) (verify-views #t)))
(let ((ordinary (define-module* '(ordinary))))
  (module-use! ordinary (resolve-interface '(hearth view)))
  (eval '(define-unchecked-component (open) (text "x")) ordinary)
  (check (fails? (lambda () (eval '(define-component (closed) (text "x")) ordinary)))
         "define-component refuses an ordinary module"))

(define (texts tree)
  (if (eq? 'text (car tree)) (list (cadddr tree)) (append-map texts (cdddr tree))))
(let* ((store (make-view-store)) (draw (lambda () (expand-view (in '(page)) #:store store))) (first (draw)))
  (check (equal? '("One" "Toggle" "a!" "b!" "end") (texts (expansion-tree first))) "the page is drawn")
  (check (eqv? 1 (assq-ref (caddr (cadddr (expansion-tree first))) 'grow)) "a use can say how it is laid out")
  ((cdar (expansion-actions first)))
  (check (equal? '("One" "Toggle" "end") (texts (expansion-tree (draw)))) "its state changes"))

(check (equal? '("-a" "*b") (texts (expansion-tree (expand-view (in '(let ((items '(("a") ("b")))) (chosen (list "b") items)))))))
       "a component cannot tell equal values apart")

;; A tree is data, so it survives being written and read.
(let* ((tree (expansion-tree (expand-view (in '(page)))))
       (copy (check-tree (json->tree (json-string->scm (scm->json-string (tree->json tree)))))))
  (check (equal? (painting-nodes (paint-tree tree #:finish identity)) (painting-nodes (paint-tree copy)))
         "an expanded tree crosses as JSON and is painted the same"))

(for-each
  (lambda (tree) (check (fails? (lambda () (check-tree tree #:most-nodes 5))) (format #f "accepted ~s" tree)))
  `((row "other" ()) (image "view" ()) (row "view" ((input . #t))) (row "view" ((press . (effect-open "x"))))
    (row "view" ((fill . "red"))) (row "view" ((gap . 1) (gap . 2))) (text "view" () 5) (text "view" ())
    (row "view" () (text "elsewhere/0" () "x")) (row "view" () (text "view/0" () "x") (text "view/0" () "y"))
    (row "view" ((fill . surface)) (text "view/fill" () "x")) (box "view" () (text "view/0" () "x"))
    (row "view" () ,@(map (lambda (i) `(text ,(format #f "view/~a" i) () "x")) (iota 9)))
    (row "view" . 5) (row "view" ((width . "evil%"))) "text" ()))
(display "view purity tests passed\n")
