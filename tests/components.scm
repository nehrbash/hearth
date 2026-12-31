;; The controls of (hearth components), driven as a panel drives them.
(use-modules (hearth components) (hearth panel-view) (hearth view) (hearth view-wire)
             ((hearth view-tree) #:select (expand-view expansion-tree)) ((hearth view-host) #:select (check-tree))
             (ice-9 match) (srfi srfi-1))
(define (check value message) (unless value (error message)))

(define panel (make-panel-view))
(define fraction 0.5)
(define picked #f)
(define nodes '())
(define (draw!)
  (set! nodes
    (vector->list
      (panel-view-nodes! panel "page"
        (panel-body 300
          (form-select "Lock after" '("Never" "1 minute") picked '(lock "screen"))
          (form-slider #f "Volume" "50%" fraction '(volume 3) #:step 0.1)
          (form-stepper "Speed" 95 'speed #:to 100 #:step 10)
          (form-toggle "Awake" #t #f))))))
(define (key-of label)
  "The node that takes the press where LABEL is shown."
  (let loop ((node (find (lambda (node) (equal? label (assq-ref node 'text))) nodes)))
    (cond ((not node) #f)
          ((assq-ref node 'input) (assq-ref node 'key))
          (else (loop (find (lambda (other) (equal? (assq-ref node 'parent) (assq-ref other 'key))) nodes))))))
(define done '())
(define (send! message)
  (let ((again? (panel-view-event! panel message (lambda (action message) (set! done (cons action done)) #t))))
    (draw!)
    again?))
(draw!)

(check (not (key-of "1 minute")) "a select is closed at first")
(check (send! (key-of "Lock after")) "a press opens it")
(check (null? done) "which is its own affair")
(check (send! `(("event" . "keypress") ("name" . "Escape") ("key" . ,(key-of "Lock after")))) "Escape closes it")
(check (not (key-of "1 minute")) "and its options go")
(send! (key-of "Lock after"))
(send! (key-of "1 minute"))
(check (equal? '((lock "screen" 1)) done) "picking an option adds its number to the action")

(define slider-key (car (find (match-lambda ((_ . action) (procedure? action))) ((@@ (hearth panel-view) panel-view-inputs) panel))))
(define (slides event) (set! done '()) (send! (acons "key" slider-key event)) done)
(check (equal? '((volume 3 0.25)) (slides '(("event" . "drag") ("within" . #(0.25 0.5))))) "a slider follows the pointer")
(check (equal? '((volume 3 0.4)) (slides '(("event" . "scroll") ("steps_y" . 1)))) "the wheel turns it down")
(check (equal? '() (slides '(("event" . "hover_enter")))) "and nothing else moves it")
(check (panel-view-stale? panel `(("event" . "drag") ("key" . ,slider-key))) "a drag outlives the drawing it causes")

(define tips (filter-map (lambda (node) (and=> (assq-ref node 'tooltip) (lambda (tip) (cons (assq-ref tip 'text) node)))) nodes))
(set! done '())
(send! (assq-ref (assoc-ref tips "More") 'key))
(check (equal? '((speed 100)) done) "a stepper stops at its end")
(check (not (key-of "Awake")) "a control without an action takes no press")

(check (expand-view (toggle-row "Sync" #t 'sync)) "a switch and a toggle row expand")
(let ((drawn (panel-view-nodes! (make-panel-view) "s" (form-row #:input 'typed #:capture '("Escape") (text "x")))))
  (check (any (lambda (node) (equal? #("Escape") (assq-ref node 'capture_keys))) (vector->list drawn))
         "a captured key is asked of the renderer"))

(let ((tree (expansion-tree (expand-view (form (form-toggle "Sync" #t 'sync) (form-stepper "Speed" 3 (lambda (n) n))
                                               (form-select "Unit" '("C" "F") 0 'unit) (form-field "City" "" #f 'city)
                                               (icon-button "close" "Close" 'close) (progress 0.4))))))
  (check (check-tree (json->tree (tree->json tree))) "the controls can come from another process"))

(display "Component tests passed\n")
