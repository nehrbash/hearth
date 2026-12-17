(define-module (guix-ui)
  #:use-module (ui)
  #:use-module (controls)
  #:use-module (theme)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:export (make-guix-ui guix-ui-update! guix-ui-activate! guix-ui-input! guix-ui-nodes
            guix-ui-data guix-ui-status guix-ui-confirming))

(define max-actions 8)
(define max-log-lines 14)

(define (field value key) (and (list? value) (ui-field value key)))
(define (items value) (cond ((vector? value) (vector->list value)) ((list? value) value) (else '())))

(define-record-type <guix-ui>
  (%make-guix-ui actions running last phase log fatal note pending confirming)
  guix-ui?
  (actions actions set-actions!)
  (running running set-running!)
  (last last-run set-last!)
  (phase phase set-phase!)
  (log log-lines set-log!)
  (fatal fatal set-fatal!)
  (note note set-note!)
  (pending pending set-pending!)
  (confirming guix-ui-confirming set-confirming!))

(define (make-guix-ui)
  (%make-guix-ui '() #f #f "" '() #f #f #f #f))

(define (guix-ui-data model) '((surface . "guix")))

(define (parse-action entry)
  (let ((id (field entry "id")) (label (field entry "label")))
    (and (string? id) (string? label)
         (list id label (eq? (field entry "confirm") #t)))))

(define (parse-running value)
  (and (list? value) (string? (field value "label"))
       (list (field value "id") (field value "label")
             (let ((s (field value "elapsed_s"))) (if (number? s) s 0)))))

(define (parse-last value)
  (and (list? value) (string? (field value "label"))
       (list (field value "label")
             (let ((e (field value "exit"))) (if (exact-integer? e) e -1))
             (eq? (field value "cancelled") #t))))

(define (guix-ui-update! model message)
  (let ((type (field message "type")))
    (cond
      ((equal? type "actions")
       (let ((error (field message "error")))
         (set-actions! model (filter identity (map parse-action (items (field message "actions")))))
         (set-actions! model (if (> (length (actions model)) max-actions)
                                 (take (actions model) max-actions)
                                 (actions model)))
         (set-fatal! model (and (string? error) error))
         #t))
      ((equal? type "state")
       (let ((lines (items (field message "log"))) (phase (field message "phase")))
         (set-running! model (parse-running (field message "running")))
         (set-last! model (parse-last (field message "last")))
         (set-phase! model (if (string? phase) phase ""))
         (set-log! model (let ((strings (filter string? lines)))
                           (if (> (length strings) max-log-lines)
                               (take-right strings max-log-lines)
                               strings)))
         (set-pending! model #f)
         (set-note! model #f)
         #t))
      ((equal? type "error")
       (set-pending! model #f)
       (set-note! model (let ((text (field message "message"))) (if (string? text) text "Guix error")))
       #t)
      ((equal? type "unavailable")
       (set-pending! model #f)
       (set-running! model #f)
       (set-fatal! model "Guix service unavailable")
       #t)
      (else #f))))

(define (format-elapsed seconds)
  (let ((s (max 0 (inexact->exact (floor seconds)))))
    (if (< s 60)
        (format #f "~as" s)
        (format #f "~am ~as" (quotient s 60) (remainder s 60)))))

(define (guix-ui-status model)
  (let ((run (running model)) (last (last-run model)))
    (cond
      ((fatal model) => identity)
      ((note model) => identity)
      (run
       (string-append "Running " (cadr run)
                      (if (string-null? (phase model)) "" (string-append " · " (phase model)))
                      " · " (format-elapsed (caddr run))))
      (last
       (let ((label (car last)) (code (cadr last)))
         (cond ((caddr last) (string-append label " cancelled"))
               ((= code -1) (string-append label " interrupted"))
               ((= code 0) (string-append label " finished"))
               (else (format #f "~a failed (exit ~a)" label code)))))
      (else "Choose an action"))))

(define (busy? model) (or (running model) (pending model)))

(define (find-action model id) (assoc id (actions model)))

(define (submit! model id send)
  (set-confirming! model #f)
  (send `((type . "run") (id . ,id)))
  (set-pending! model #t)
  (set-note! model #f)
  #t)

(define (confirm! model send)
  (let ((id (guix-ui-confirming model)))
    (and id (find-action model id) (not (busy? model)) (submit! model id send))))

(define (guix-ui-activate! model key send)
  (cond
    ((equal? key "guix-confirm") (confirm! model send))
    ((equal? key "guix-cancel-confirm")
     (and (guix-ui-confirming model) (begin (set-confirming! model #f) #t)))
    ((guix-ui-confirming model) #f)
    ((equal? key "guix-cancel")
     (and (running model) (begin (send '((type . "cancel"))) #t)))
    ((and (string? key) (string-prefix? "guix-run-" key))
     (let ((action (find-action model (substring key 9))))
       (cond ((not action) #f)
             ((busy? model) #f)
             ((caddr action) (set-confirming! model (car action)) #t)
             (else (submit! model (car action) send)))))
    (else #f)))

(define (guix-ui-input! model message send)
  (let ((event (field message "event")) (name (field message "name")))
    (cond
      ((equal? event "activate") (guix-ui-activate! model (field message "key") send))
      ((and (equal? event "keypress") (equal? name "Escape") (guix-ui-confirming model))
       (guix-ui-activate! model "guix-cancel-confirm" send))
      ((and (equal? event "keypress") (equal? name "Return") (guix-ui-confirming model))
       (confirm! model send))
      (else #f))))

(define (guix-ui-nodes model)
  (let* ((muted (theme-color 'text-muted))
         (size (lambda (name) (assq-ref font-size name)))
         (confirming (guix-ui-confirming model))
         (idle? (and (not confirming) (not (busy? model))))
         (card
           (lambda (action)
             (let ((id (car action)))
               (layout-row (string-append "guix-card-" id)
                           '((align . "center") (gap . 12) (padding . #(8 12 8 12)))
                 (layout-fill (string-append "guix-card-" id "-bg")
                              (theme-color (if (equal? id confirming) 'primary-soft 'surface-raised)))
                 (layout-text (string-append "guix-name-" id) (cadr action)
                              #:size (size 'large) #:style '((grow . 1)))
                 (layout-button (string-append "guix-run-" id) (if (caddr action) "Choose…" "Run")
                                idle? 'primary-soft #:text-size (size 'larger))))))
         (log-pane
           (apply layout-column "guix-log-pane"
                  '((gap . 2) (padding . 12) (min_height . 40))
             (layout-fill "guix-log-pane-bg" (theme-color 'surface-raised))
             (map (lambda (line index)
                    (layout-text (string-append "guix-log-" (number->string index)) line
                                 #:size (size 'small) #:color muted))
                  (log-lines model) (iota (length (log-lines model))))))
         (overlay
           (and confirming
                (let ((entry (find-action model confirming)))
                  (layout-column "guix-confirm-overlay"
                                 '((position . "absolute") (left . 0) (top . 0) (right . 0)
                                   (bottom . 0) (align . "center") (justify . "center"))
                    (layout-fill "guix-confirm-scrim" (theme-color 'scrim) #:input? #t #:order 0)
                    (layout-column "guix-confirm-card" '((width . 440) (padding . 24) (gap . 12))
                      (layout-fill "guix-confirm-card-bg" (theme-color 'surface-raised) #:order 0)
                      (layout-text "guix-confirm-title"
                                   (format #f "~a now?" (if entry (cadr entry) confirming))
                                   #:size (size 'extra-large) #:overflow "wrap")
                      (layout-text "guix-confirm-detail" "This runs in the background."
                                   #:size (size 'larger) #:color muted #:overflow "wrap")
                      (layout-row "guix-confirm-actions" '((gap . 12))
                        (layout-button "guix-confirm" "Confirm" #t 'primary
                                       #:text-size (size 'larger) #:layout '((grow . 1)))
                        (layout-button "guix-cancel-confirm" "Cancel" #t 'surface
                                       #:text-size (size 'larger) #:layout '((grow . 1)))))))))
         (nodes
           (layout-column "guix-panel" '((width . 640) (padding . 20) (gap . 12))
             (layout-row "guix-header" '((align . "center") (gap . 12))
               (layout-column "guix-heading" '((grow . 1) (gap . 4))
                 (layout-text "guix-title" "Guix" #:size (size 'extra-large))
                 (layout-text "guix-status" (guix-ui-status model)
                              #:size (size 'larger) #:color muted))
               (and (running model)
                    (layout-button "guix-cancel" "Cancel" (not confirming) 'surface-raised
                                   #:text-size (size 'larger))))
             (apply layout-column "guix-actions" '((gap . 8)) (map card (actions model)))
             log-pane
             overlay)))
    (list->vector
      (cons `((key . "guix-focus") (parent . "guix-panel") (kind . "rect")
              (bounds . #(0 0 1 1)) (color . ,(theme-color 'surface)) (input . #t)
              (autofocus . #t))
            nodes))))
