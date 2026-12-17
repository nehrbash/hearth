(define-module (session-ui)
  #:use-module (ui)
  #:use-module (controls)
  #:use-module (theme)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:export (make-session-ui session-actions session-activate! session-input!
            session-message! session-nodes session-data session-closed?
            session-confirming session-status session-pending?))

(define (field value key)
  (and (list? value) (ui-field value key)))

;; (id label needs-confirmation? description); the commands themselves live in
;; the desktop worker so the panel can only name an action, never a command line.
(define session-actions
  '(("lock" "Lock" #f "Lock this session")
    ("logout" "Log out" #t "End this session and close every window")
    ("suspend" "Suspend" #t "Suspend the system to memory")
    ("reboot" "Reboot" #t "Restart the machine")
    ("poweroff" "Power off" #t "Shut the machine down")))

(define-record-type <session-ui>
  (%make-session-ui confirming pending status counter view closed?)
  session-ui?
  (confirming session-confirming set-confirming!)
  (pending pending set-pending!)
  (status session-status set-status!)
  (counter counter set-counter!)
  (view view set-view!)
  (closed? session-closed? set-closed!))

(define (make-session-ui)
  (%make-session-ui #f #f "Choose a session action" 0 0 #f))

(define (session-pending? model) (and (pending model) #t))

(define (session-data model)
  `((sensitive . #t) (surface . "session")
    (status . ,(session-status model))
    (confirming . ,(or (session-confirming model) 'null))))

(define (action-entry id) (assoc id session-actions))
(define (action-label id) (cadr (action-entry id)))

(define (touch! model status)
  (when status (set-status! model status))
  (set-view! model (+ 1 (view model)))
  #t)

(define (begin-confirmation! model id)
  (set-confirming! model id)
  (touch! model (format #f "Confirm: ~a" (action-label id))))

(define (cancel-confirmation! model)
  (set-confirming! model #f)
  (touch! model "Cancelled"))

(define (submit! model id send!)
  (set-confirming! model #f)
  (let ((request-id (format #f "session-~a" (+ 1 (counter model)))))
    (set-counter! model (+ 1 (counter model)))
    (catch #t
      (lambda ()
        (send! "desktop" `((request_id . ,request-id) (type . "session_action")
                           (action . ,id)))
        (set-pending! model request-id)
        (touch! model (format #f "~a requested" (action-label id))))
      (lambda _
        (set-pending! model #f)
        (touch! model (format #f "~a unavailable" (action-label id)))))))

(define (request-action! model id send!)
  (let ((entry (action-entry id)))
    (cond ((not entry) #f)
          ((pending model) #f)
          ((caddr entry) (begin-confirmation! model id))
          (else (submit! model id send!)))))

(define (confirm! model send!)
  (let ((id (session-confirming model)))
    (and id (action-entry id) (not (pending model)) (submit! model id send!))))

(define (session-activate! model key send!)
  (cond
    ((equal? key "session-confirm") (confirm! model send!))
    ((equal? key "session-cancel") (and (session-confirming model) (cancel-confirmation! model)))
    ((session-confirming model) #f)
    ((and (string? key) (> (string-length key) 15)
          (equal? (substring key 0 15) "session-action-"))
     (request-action! model (substring key 15) send!))
    (else #f)))

(define (session-message! model worker-name message)
  (unless (equal? worker-name "desktop") (error "Unknown session worker" worker-name))
  (let ((id (field message "request_id")))
    (cond
      ((equal? (field message "type") "unavailable")
       (set-pending! model #f)
       (touch! model "Session service unavailable"))
      ((not (and id (equal? id (pending model)))) #f)
      (else
        (set-pending! model #f)
        (touch! model (if (eq? (field message "ok") #t)
                          "Request accepted"
                          (format #f "Failed: ~a" (or (field message "error") "unknown error"))))))))

(define (session-input! model message send!)
  (let ((event (field message "event")) (name (field message "name")))
    (cond
      ((equal? event "activate") (session-activate! model (field message "key") send!))
      ((equal? event "keypress")
       (cond ((equal? name "Escape")
              (if (session-confirming model)
                  (cancel-confirmation! model)
                  (begin (set-closed! model #t) #t)))
             ((and (equal? name "Return") (session-confirming model))
              (confirm! model send!))
             (else #f)))
      (else #f))))

;; Siblings paint by `order`, so the overlay outranks the panel's own children and the
;; card outranks the scrim inside it.
(define (with-order order nodes)
  (cons (acons 'order order (alist-delete 'order (car nodes))) (cdr nodes)))

(define (confirm-dialog id)
  (let ((size (lambda (name) (assq-ref font-size name))))
    (with-order 10
      (layout-column "session-confirm-overlay"
                     '((position . "absolute") (left . 0) (top . 0) (right . 0) (bottom . 0)
                       (align . "center") (justify . "center"))
        (layout-fill "session-confirm-scrim" (theme-color 'scrim) #:input? #t #:order 0)
        (with-order 1
          (layout-column "session-confirm-card" '((width . 440) (padding . 24) (gap . 12))
            (layout-fill "session-confirm-card-bg" (theme-color 'surface-raised))
            (layout-text "session-confirm-title" (format #f "~a now?" (action-label id))
                         #:size (size 'extra-large))
            (layout-text "session-confirm-detail" (cadddr (action-entry id))
                         #:size (size 'larger) #:color (theme-color 'text-muted)
                         #:overflow "wrap")
            (layout-row "session-confirm-buttons" '((gap . 12) (padding . #(8 0 0 0)))
              (layout-button "session-confirm" "Confirm" #t 'primary
                             #:text-size (size 'larger) #:layout '((grow . 1)))
              (layout-button "session-cancel" "Cancel" #t 'surface
                             #:text-size (size 'larger) #:layout '((grow . 1))))))))))

(define (session-nodes model)
  (let* ((muted (theme-color 'text-muted))
         (size (lambda (name) (assq-ref font-size name)))
         (confirming (session-confirming model))
         (idle? (and (not confirming) (not (pending model))))
         (card
           (lambda (entry)
             (let* ((id (car entry)) (suffix (string-append "-" id)))
               (layout-row (string-append "session-card" suffix)
                           '((align . "center") (gap . 12) (padding . #(10 16 10 16)))
                 (layout-fill (string-append "session-card" suffix "-bg")
                              (theme-color (if (equal? id confirming) 'primary-soft 'surface-raised)))
                 (layout-column (string-append "session-info" suffix) '((grow . 1) (gap . 2))
                   (layout-text (string-append "session-name" suffix) (cadr entry)
                                #:size (size 'large))
                   (layout-text (string-append "session-desc" suffix) (cadddr entry)
                                #:color muted))
                 (layout-button (string-append "session-action" suffix)
                                (if (caddr entry) "Choose…" "Run") idle? 'primary-soft
                                #:text-size (size 'larger) #:layout '((width . 120))))))))
    (list->vector
      (cons
        `((key . "session-focus") (parent . "session-panel") (kind . "rect")
          (bounds . #(0 0 1 1)) (color . ,(theme-color 'surface)) (input . #t)
          (autofocus . #t))
        (layout-column "session-panel" '((width . 560) (padding . 24) (gap . 12))
          (layout-column "session-heading" '((gap . 4))
            (layout-text "session-title" "Session" #:size (size 'extra-large))
            (layout-text "session-status" (session-status model)
                         #:size (size 'larger) #:color muted))
          (apply layout-column "session-cards" '((gap . 12) (padding . #(8 0 0 0)))
                 (map card session-actions))
          (layout-text "session-footer" "Esc closes" #:size (size 'small) #:color muted)
          (and confirming (confirm-dialog confirming)))))))
