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

(define (session-nodes model)
  (let ((nodes '()) (muted (theme-color 'text-muted)) (text-color (theme-color 'text))
        (confirming (session-confirming model)))
    (define (add node) (set! nodes (cons node nodes)))
    (define (label key x y w h text size color)
      (add `((key . ,key) (kind . "text") (order . 2) (bounds . ,(vector x y w h))
             (text . ,text) (font_size . ,size) (color . ,color))))
    (define (button key caption x y w enabled? style)
      (for-each add (scene-button-nodes key x y w 40 caption enabled? style
                                        #:text-size (assq-ref font-size 'larger))))
    (add `((key . "background") (kind . "rect") (bounds . #(0 0 720 760))
           (color . ,(theme-color 'background))))
    (add `((key . "session-focus") (kind . "rect") (bounds . #(0 0 1 1))
           (color . ,(theme-color 'background)) (input . #t) (autofocus . #t)))
    (label "session-title" 24 18 672 38 "Session" (assq-ref font-size 'extra-large) text-color)
    (label "session-status" 24 62 672 26 (session-status model) (assq-ref font-size 'larger) muted)
    (for-each
      (lambda (entry index)
        (let* ((id (car entry)) (y (+ 112 (* index 72)))
               (selected? (equal? id confirming)))
          (add `((key . ,(string-append "session-card-" id)) (kind . "rect")
                 (bounds . ,(vector 24 y 672 60))
                 (color . ,(theme-color (if selected? 'primary-soft 'surface)))))
          (label (string-append "session-name-" id) 40 (+ y 8) 300 26 (cadr entry)
                 (assq-ref font-size 'large) text-color)
          (label (string-append "session-desc-" id) 40 (+ y 34) 420 20 (cadddr entry)
                 (assq-ref font-size 'normal) muted)
          (button (string-append "session-action-" id)
                  (if (caddr entry) "Choose…" "Run") 540 (+ y 10) 140
                  (and (not confirming) (not (pending model))) 'primary-soft)))
      session-actions (iota (length session-actions)))
    (when confirming
      (add `((key . "session-confirm-scrim") (kind . "rect") (order . 4)
             (bounds . #(0 0 720 760)) (color . ,(theme-color 'scrim))))
      (add `((key . "session-confirm-card") (kind . "rect") (order . 4)
             (bounds . #(110 280 500 200)) (color . ,(theme-color 'surface-raised))))
      (label "session-confirm-title" 134 300 452 34
             (format #f "~a now?" (action-label confirming))
             (assq-ref font-size 'extra-large) text-color)
      (label "session-confirm-detail" 134 342 452 48 (cadddr (action-entry confirming))
             (assq-ref font-size 'larger) muted)
      (for-each (lambda (node) (add (acons 'order 5 (alist-delete 'order node))))
                (scene-button-nodes "session-confirm" 134 410 200 44 "Confirm" #t 'primary
                                    #:text-size (assq-ref font-size 'larger)))
      (for-each (lambda (node) (add (acons 'order 5 (alist-delete 'order node))))
                (scene-button-nodes "session-cancel" 386 410 200 44 "Cancel" #t 'surface
                                    #:text-size (assq-ref font-size 'larger))))
    (label "session-footer" 24 724 672 20
           "Esc closes" (assq-ref font-size 'small) muted)
    (list->vector (reverse nodes))))
