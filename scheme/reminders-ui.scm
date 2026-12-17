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

(define action-captions
  '("Toggle clock-in reminders" "Toggle Pomodoro on clock-in" "End break" "Clock out"))

(define (state-card state model)
  (let* ((muted (theme-color 'text-muted))
         (size (lambda (name) (assq-ref font-size name)))
         (pomodoro (field state "pomodoro")) (prefs (field state "prefs"))
         (clocked-in? (field pomodoro "clocked-in")) (on-break? (field pomodoro "on-break"))
         (due? (and (not clocked-in?) (not on-break?) (field prefs "clock-in-reminders")))
         (left (remaining model)))
    (layout-column "reminders-card" '((padding . 16) (gap . 6))
      (layout-fill "reminders-card-bg" (theme-color 'surface-raised))
      (layout-text "reminders-headline"
                   (cond (on-break? "On a break")
                         (clocked-in? (format #f "Clocked in · ~a"
                                              (or (field pomodoro "task") "")))
                         (due? "Clock-in reminder due")
                         (else "Not clocked in"))
                   #:size (size 'large) #:color (theme-color (if due? 'primary 'text)))
      (layout-text "reminders-pomodoro"
                   (cond (left (format #f "~a · ~a remaining"
                                       (if on-break? "Break" "Pomodoro") (clock-text left)))
                         ((field pomodoro "enabled") "Pomodoro idle")
                         (else "Pomodoro disabled"))
                   #:size (size 'larger) #:color muted)
      (layout-text "reminders-clock-in"
                   (format #f "Clock-in reminders ~a"
                           (if (field prefs "clock-in-reminders") "on" "off"))
                   #:color muted)
      (layout-text "reminders-auto-pomodoro"
                   (format #f "Pomodoro on clock-in ~a"
                           (if (field prefs "pomodoro-on-clock-in") "on" "off"))
                   #:color muted)
      (layout-text "reminders-counts"
                   (format #f "~a tasks · ~a visible · filter ~a"
                           (field (field state "counts") "total")
                           (field (field state "counts") "visible") (field state "filter"))
                   #:color muted))))

(define (reminders-nodes model)
  (let* ((muted (theme-color 'text-muted))
         (size (lambda (name) (assq-ref font-size name)))
         (state (snapshot model)))
    (list->vector
      (cons
        `((key . "reminders-focus") (parent . "reminders-panel") (kind . "rect")
          (bounds . #(0 0 1 1)) (color . ,(theme-color 'surface)) (input . #t)
          (autofocus . #t))
        (layout-column "reminders-panel" '((width . 560) (padding . 24) (gap . 12))
          (layout-column "reminders-heading" '((gap . 4))
            (layout-text "reminders-title" "Reminders" #:size (size 'extra-large))
            (layout-text "reminders-status" (reminders-status model)
                         #:size (size 'larger) #:color muted))
          (if state
              (state-card state model)
              (layout-text "reminders-unavailable" "Task state is not available"
                           #:size (size 'large) #:color muted
                           #:style '((padding . #(8 0 8 0)))))
          (apply layout-column "reminders-actions" '((gap . 8))
                 (map (lambda (id caption)
                        (layout-button (string-append "reminder-action-" id) caption
                                       (and (not (pending model)) (action-available? model id))
                                       'primary-soft #:text-size (size 'larger)))
                      reminders-actions action-captions))
          (layout-text "reminders-footer" "Actions go through Emacs · Esc closes"
                       #:size (size 'small) #:color muted))))))
