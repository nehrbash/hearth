(define-module (hearth panel-view)
  #:use-module (hearth ui)
  #:use-module (hearth view-host)
  #:use-module (srfi srfi-9)
  #:export (make-panel-view panel-view-nodes! panel-view-event! panel-view-stale?
            panel-view-action panel-view-actions))

;; A panel, or part of one, whose content is a view: what the view keeps between renders, and what
;; is on screen does. See docs/view.md.

(define-record-type <panel-view>
  (%make-panel-view store painter actions inputs)
  panel-view?
  (store panel-view-store)
  (painter panel-view-painter)
  (actions panel-view-actions set-panel-view-actions!) ; (NODE-KEY . ACTION)
  (inputs panel-view-inputs set-panel-view-inputs!))   ; likewise, for other events than a press

(define (make-panel-view) (%make-panel-view (make-view-store) (make-painter) '() '()))

(define* (panel-view-nodes! panel key view #:key (focus? #t) still? context (finish identity))
  "The nodes of VIEW for the `panel-nodes' hook, the root first. KEY names the root. FOCUS? adds an
invisible node that takes the keyboard when the panel opens, so that no control starts out focused."
  (let ((drawn (render-view view #:key key #:store (panel-view-store panel) #:still? still?
                            #:painter (panel-view-painter panel) #:context context #:finish finish)))
    (set-panel-view-actions! panel (rendering-actions drawn))
    (set-panel-view-inputs! panel (rendering-inputs drawn))
    (let ((nodes (rendering-nodes drawn)))
      (list->vector
        (if focus?
            (cons* (car nodes)
                   `((key . ,(string-append key "-focus")) (parent . ,key) (kind . "rect")
                     (bounds . #(0 0 1 1)) (color . #(0 0 0 0)) (input . #t) (autofocus . #t))
                   (cdr nodes))
            nodes)))))

(define (panel-view-action panel node-key)
  "What the node with NODE-KEY does when pressed or, if it cannot be, with other input; or #f."
  (or (assoc-ref (panel-view-actions panel) node-key)
      (assoc-ref (panel-view-inputs panel) node-key)))

(define (panel-view-event! panel message perform)
  "Do what MESSAGE, an input event or just a node key that was pressed, asks of the view. PERFORM
takes an action that is data and the message. Returns whether to draw again, or #f when the view
has no part in it."
  (let* ((press? (string? message))
         (key (if press? message (ui-field message "key")))
         (press? (or press? (equal? "activate" (ui-field message "event"))))
         (action (assoc-ref (if press? (panel-view-actions panel) (panel-view-inputs panel)) key)))
    (and action
         ;; A procedure changes state of its component, and may return an action for the host.
         (let ((result (cond ((not (procedure? action)) action) (press? (action)) (else (action message)))))
           (if (or (pair? result) (symbol? result))
               (or (perform result message) (procedure? action))
               (and result #t))))))

(define (panel-view-stale? panel message)
  "For the `panel-input-stale?' hook: whether MESSAGE still counts after the view was drawn again."
  (and (member (ui-field message "event") '("text" "keypress" "drag" "release" "cancel"))
       (assoc-ref (panel-view-inputs panel) (ui-field message "key"))
       #t))
