(define-module (reminders-ui)
  #:use-module (ui)
  #:use-module (services)
  #:use-module (controls)
  #:use-module (theme)
  #:use-module (json)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:use-module (srfi srfi-13)
  #:export (make-reminders-ui reminders-message! reminders-nodes reminders-data
            reminders-activate! reminders-input! reminders-tick! reminders-closed?
            reminders-status reminders-pending? reminders-actions))

(define stale-after-ms 15000)

(define (field value key)
  (and (list? value) (ui-field value key)))
(define (wall-ms)
  (let ((now (gettimeofday))) (+ (* 1000 (car now)) (quotient (cdr now) 1000))))
(define (short value limit)
  (let ((text (if (string? value) (string-join (string-tokenize value) " ") "")))
    (if (> (string-length text) limit) (string-append (substring text 0 (- limit 1)) "…") text)))

;; Each id maps to one fixed Emacs task API call made by the desktop worker.
(define reminders-actions
  '("toggle-clock-in-reminders" "toggle-pomodoro-on-clock-in" "end-break" "clock-out"))

(define-record-type <reminders-ui>
  (%make-reminders-ui envelope updated stale now pending status counter view closed?)
  reminders-ui?
  (envelope envelope set-envelope!)
  (updated updated set-updated!)
  (stale stale? set-stale!)
  (now now set-now!)
  (pending pending set-pending!)
  (status reminders-status set-status!)
  (counter counter set-counter!)
  (view view set-view!)
  (closed? reminders-closed? set-closed!))

(define (make-reminders-ui)
  (%make-reminders-ui #f #f #f (wall-ms) #f "Waiting for task observation" 0 0 #f))

(define (reminders-pending? model) (and (pending model) #t))

(define (touch! model)
  (set-view! model (+ 1 (view model)))
  #t)

(define (snapshot model)
  (let ((item (envelope model)))
    (and item (not (stale? model)) (equal? (field item "status") "available")
         (field item "state"))))

(define (reminders-data model)
  `((sensitive . #t) (surface . "reminders")
    (status . ,(cond ((not (envelope model)) "unavailable")
                     ((stale? model) "stale")
                     (else (field (envelope model) "status"))))))

(define (remaining model)
  (let ((state (snapshot model)))
    (and state
         (let ((pomodoro (field state "pomodoro")))
           (and (field pomodoro "enabled")
                (or (field pomodoro "clocked-in") (field pomodoro "on-break"))
                (let ((elapsed (max 0 (inexact->exact
                                        (floor (- (/ (now model) 1000.0)
                                                  (field state "generated_at")))))))
                  (max 0 (- (field pomodoro "remaining-seconds") elapsed))))))))

(define (reminders-message! model worker-name message)
  (cond
    ((equal? worker-name "tasks")
     (let* ((decoded (hearth-service-decode (scm->json-string message)))
            (timestamp (field decoded "observed_at_ms")))
       (unless (equal? "tasks" (field decoded "service"))
         (error "Reminders worker sent the wrong service" (field decoded "service")))
       (if (and (updated model) (< timestamp (updated model)))
           #f
           (begin
             (set-envelope! model decoded)
             (set-updated! model timestamp)
             (set-stale! model #f)
             (set-status! model (if (equal? (field decoded "status") "available")
                                    "Live observation"
                                    (format #f "Unavailable · ~a"
                                            (short (field decoded "error") 48))))
             (touch! model)))))
    ((equal? worker-name "desktop")
     (let ((id (field message "request_id")))
       (cond
         ((equal? (field message "type") "unavailable")
          (set-pending! model #f)
          (set-status! model "Task service unavailable")
          (touch! model))
         ((not (and id (equal? id (pending model)))) #f)
         (else
           (set-pending! model #f)
           (set-status! model (if (eq? (field message "ok") #t)
                                  "Request sent to Emacs"
                                  (format #f "Failed: ~a" (short (field message "error") 64))))
           (touch! model)))))
    (else (error "Unknown reminders worker" worker-name))))

(define (reminders-tick! model timestamp)
  (let ((before (remaining model)))
    (set-now! model timestamp)
    (when (and (updated model) (not (stale? model))
               (> (- timestamp (updated model)) stale-after-ms))
      (set-stale! model #t)
      (set-status! model "Observation stale"))
    (and (or (stale? model) (not (equal? before (remaining model))))
         (touch! model))))

(define (action-available? model id)
  (let* ((state (snapshot model)) (pomodoro (field state "pomodoro")))
    (and state
         (cond ((equal? id "end-break") (field pomodoro "on-break"))
               ((equal? id "clock-out") (field pomodoro "clocked-in"))
               (else #t)))))

(define (reminders-activate! model key send!)
  (let ((id (and (string? key) (string-prefix? "reminder-action-" key)
                 (substring key 16))))
    (and id (member id reminders-actions)
         (not (pending model)) (action-available? model id)
         (let ((request-id (format #f "reminder-~a" (+ 1 (counter model)))))
           (set-counter! model (+ 1 (counter model)))
           (catch #t
             (lambda ()
               (send! "desktop" `((request_id . ,request-id) (type . "task_action")
                                  (action . ,id)))
               (set-pending! model request-id)
               (set-status! model "Sending to Emacs…"))
             (lambda _
               (set-pending! model #f)
               (set-status! model "Task service unavailable")))
           (touch! model)))))

(define (reminders-input! model message send!)
  (let ((event (field message "event")) (name (field message "name")))
    (cond
      ((equal? event "activate") (reminders-activate! model (field message "key") send!))
      ((and (equal? event "keypress") (equal? name "Escape")) (set-closed! model #t) #t)
      (else #f))))

(define (clock-text seconds)
  (format #f "~a:~2,'0d" (quotient seconds 60) (modulo seconds 60)))

(define (reminders-nodes model)
  (let ((nodes '()) (muted (theme-color 'text-muted)) (text-color (theme-color 'text))
        (state (snapshot model)))
    (define (add node) (set! nodes (cons node nodes)))
    (define (label key x y w h text size color)
      (add `((key . ,key) (kind . "text") (order . 2) (bounds . ,(vector x y w h))
             (text . ,text) (font_size . ,size) (color . ,color))))
    (add `((key . "background") (kind . "rect") (bounds . #(0 0 720 760))
           (color . ,(theme-color 'background))))
    (add `((key . "reminders-focus") (kind . "rect") (bounds . #(0 0 1 1))
           (color . ,(theme-color 'background)) (input . #t) (autofocus . #t)))
    (label "reminders-title" 24 18 672 38 "Reminders" (assq-ref font-size 'extra-large) text-color)
    (label "reminders-status" 24 62 672 26 (reminders-status model)
           (assq-ref font-size 'larger) muted)
    (if (not state)
        (label "reminders-unavailable" 24 112 672 40 "Task state is not available"
               (assq-ref font-size 'large) muted)
        (let* ((pomodoro (field state "pomodoro")) (prefs (field state "prefs"))
               (clocked-in? (field pomodoro "clocked-in")) (on-break? (field pomodoro "on-break"))
               (due? (and (not clocked-in?) (not on-break?) (field prefs "clock-in-reminders")))
               (left (remaining model)))
          (add `((key . "reminders-card") (kind . "rect") (bounds . #(24 104 672 210))
                 (color . ,(theme-color 'surface))))
          (label "reminders-headline" 40 118 640 32
                 (cond (on-break? "On a break")
                       (clocked-in? (format #f "Clocked in · ~a"
                                            (short (or (field pomodoro "task") "") 56)))
                       (due? "Clock-in reminder due")
                       (else "Not clocked in"))
                 (assq-ref font-size 'large) (if due? (theme-color 'primary) text-color))
          (label "reminders-pomodoro" 40 156 640 26
                 (cond (left (format #f "~a · ~a remaining"
                                     (if on-break? "Break" "Pomodoro") (clock-text left)))
                       ((field pomodoro "enabled") "Pomodoro idle")
                       (else "Pomodoro disabled"))
                 (assq-ref font-size 'larger) muted)
          (label "reminders-clock-in" 40 190 640 24
                 (format #f "Clock-in reminders ~a" (if (field prefs "clock-in-reminders") "on" "off"))
                 (assq-ref font-size 'normal) muted)
          (label "reminders-auto-pomodoro" 40 216 640 24
                 (format #f "Pomodoro on clock-in ~a"
                         (if (field prefs "pomodoro-on-clock-in") "on" "off"))
                 (assq-ref font-size 'normal) muted)
          (label "reminders-counts" 40 242 640 24
                 (format #f "~a tasks · ~a visible · filter ~a"
                         (field (field state "counts") "total")
                         (field (field state "counts") "visible") (field state "filter"))
                 (assq-ref font-size 'normal) muted)))
    (for-each
      (lambda (id caption index)
        (let ((enabled? (and (not (pending model)) (action-available? model id))))
          (for-each add
            (scene-button-nodes (string-append "reminder-action-" id)
                                24 (+ 340 (* index 56)) 672 44 caption enabled? 'primary-soft
                                #:text-size (assq-ref font-size 'larger)))))
      reminders-actions
      '("Toggle clock-in reminders" "Toggle Pomodoro on clock-in" "End break" "Clock out")
      (iota (length reminders-actions)))
    (label "reminders-footer" 24 724 672 20
           "Actions go through Emacs · Esc closes" (assq-ref font-size 'small) muted)
    (list->vector (reverse nodes))))
