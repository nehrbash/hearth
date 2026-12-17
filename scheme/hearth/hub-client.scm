(define-module (hearth hub-client)
  #:use-module (json)
  #:use-module (rnrs bytevectors)
  #:use-module (ice-9 match)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:export (hub-socket-path make-hub-client hub-client-close!
            hub-client-read-port hub-client-write-port hub-client-timeout
            hub-client-poll! hub-client-subscribe! hub-client-unsubscribe!
            hub-client-action! hub-client-lease! hub-client-release!
            hub-client-line! hub-client-connected? hub-client-instance
            hub-client-subscriber hub-client-latest hub-client-generation
            hub-client-failed?))

;; Frames and events are parsed JSON alists with string keys. Synthesized
;; events (connected, disconnected, instance-changed, unavailable, result)
;; have the same shape as hub frames.

(define major 1)
(define max-frame (+ 1048576 4096))
(define max-body 16384)
(define max-id 116)
(define max-queued-frames 256)
(define max-queued-bytes (* 4 1024 1024))
(define hello-deadline-ms 2000)
(define backoff-min-ms 100)
(define backoff-max-ms 5000)
;; Linux MSG_NOSIGNAL, which Guile does not export: a lost hub must not
;; SIGPIPE a caller that left the default disposition.
(define msg-nosignal #x4000)

(define (hub-socket-path)
  (let ((runtime (getenv "XDG_RUNTIME_DIR")))
    (unless (and runtime (> (string-length runtime) 0))
      (error "XDG_RUNTIME_DIR is not set"))
    (string-append runtime "/hearth/hub.sock")))

(define (monotonic-ms)
  (quotient (* 1000 (get-internal-real-time)) internal-time-units-per-second))

(define (field object key)
  (and (pair? object) (let ((entry (assoc key object))) (and entry (cdr entry)))))

(define-record-type <hub-client>
  (%make-hub-client path label now sock state instance subscriber generations
                    latest wanted leased pending out inbuf attempt-at backoff
                    deadline events counter)
  hub-client?
  (path client-path)
  (label client-label)
  (now client-now)
  (sock client-sock set-client-sock!)
  ;; disconnected, handshaking, ready or failed (incompatible major)
  (state client-state set-client-state!)
  (instance client-instance set-client-instance!)
  (subscriber client-subscriber set-client-subscriber!)
  (generations client-generations)
  (latest client-latest)
  (wanted client-wanted set-client-wanted!)
  (leased client-leased set-client-leased!)
  ;; request_id -> (service . #f)
  (pending client-pending)
  (out client-out set-client-out!)
  (inbuf client-inbuf set-client-inbuf!)
  (attempt-at client-attempt-at set-client-attempt-at!)
  (backoff client-delay set-client-delay!)
  (deadline client-deadline set-client-deadline!)
  (events client-events set-client-events!)
  (counter client-counter set-client-counter!))

;; Creates a client that connects lazily from hub-client-poll!. NOW is a
;; millisecond clock, injectable for tests.
(define* (make-hub-client #:key (path (hub-socket-path)) (label "hearth")
                          (now monotonic-ms))
  (%make-hub-client path label now #f 'disconnected #f #f (make-hash-table)
                    (make-hash-table) '() '() (make-hash-table) '()
                    (make-bytevector 0) (now) backoff-min-ms #f '() 0))

(define (hub-client-connected? c) (eq? 'ready (client-state c)))
(define (hub-client-failed? c) (eq? 'failed (client-state c)))
(define (hub-client-instance c) (client-instance c))
(define (hub-client-subscriber c) (client-subscriber c))
(define (hub-client-generation c service) (hash-ref (client-generations c) service #f))
(define (hub-client-latest c service) (hash-ref (client-latest c) service #f))

(define (emit! c event) (set-client-events! c (cons event (client-events c))))

(define (unavailable-event service error-text)
  `(("type" . "unavailable") ("service" . ,service) ("error" . ,error-text)))

(define (result-event service id status error-text)
  `(("type" . "result") ("service" . ,service) ("request_id" . ,id)
    ("body" . (("type" . "result") ("request_id" . ,id) ("status" . ,status)
               ("error" . ,error-text)))))

;; Output queue entries are (bytes offset . id-or-#f); offset 0 means nothing
;; reached the socket, so the hub cannot have seen the request.
(define (enqueue! c value id)
  (set-client-out! c (append (client-out c)
                             (list (cons* (string->utf8 (string-append (scm->json-string value) "\n"))
                                          0 id)))))

;; The hub stops reading a client it has stalled on, so actions and lines are
;; refused rather than queued without bound until it disconnects.
(define (queue-full? c)
  (let ((out (client-out c)))
    (or (>= (length out) max-queued-frames)
        (>= (fold (lambda (entry total) (+ total (bytevector-length (car entry)))) 0 out)
            max-queued-bytes))))

(define (would-block? key args)
  (and (eq? key 'system-error)
       (memv (system-error-errno (cons key args)) (list EAGAIN EWOULDBLOCK EINTR))))

;; Returns 'ok, 'blocked or 'dead.
(define (flush! c)
  (let loop ()
    (match (client-out c)
      (() 'ok)
      (((bytes offset . id) . rest)
       (let* ((total (bytevector-length bytes))
              (chunk (make-bytevector (- total offset))))
         (bytevector-copy! bytes offset chunk 0 (- total offset))
         (let ((sent (catch 'system-error
                       (lambda () (send (client-sock c) chunk msg-nosignal))
                       (lambda (key . args) (if (would-block? key args) 'blocked 'dead)))))
           (cond
            ((eq? sent 'dead) 'dead)
            ((eq? sent 'blocked) 'blocked)
            ((>= (+ offset sent) total)
             (set-client-out! c rest)
             (loop))
            (else
             (set-client-out! c (cons (cons* bytes (+ offset sent) id) rest))
             'blocked))))))))

(define (settle-queued! c)
  (for-each
   (lambda (entry)
     (let ((id (cddr entry)))
       (when id
         (let ((pending (hash-ref (client-pending c) id)))
           (when pending
             (hash-remove! (client-pending c) id)
             (emit! c (if (zero? (cadr entry))
                          (result-event (car pending) id "rejected" "Hub connection lost")
                          (result-event (car pending) id "unknown"
                                        "Hub connection lost; outcome unknown"))))))))
   (client-out c)))

;; Only a drop after a completed hello reconnects at once; a hub that closes
;; during the handshake (connection limit, deadline) gets the backoff.
(define (disconnect! c reason)
  (define was-ready (eq? 'ready (client-state c)))
  (when (client-sock c)
    (false-if-exception (close-port (client-sock c)))
    (set-client-sock! c #f))
  (unless (eq? 'failed (client-state c))
    (set-client-state! c 'disconnected))
  (settle-queued! c)
  (set-client-out! c '())
  (let ((ids (hash-map->list (lambda (id pending) (cons id (car pending))) (client-pending c))))
    (for-each
     (lambda (entry)
       (hash-remove! (client-pending c) (car entry))
       (emit! c (result-event (cdr entry) (car entry) "unknown"
                              "Hub connection lost; outcome unknown")))
     (sort ids (lambda (a b) (string<? (car a) (car b))))))
  (set-client-inbuf! c (make-bytevector 0))
  (set-client-deadline! c #f)
  (hash-clear! (client-latest c))
  (emit! c `(("type" . "disconnected") ("reason" . ,reason)))
  (for-each (lambda (service) (emit! c (unavailable-event service reason)))
            (reverse (client-wanted c)))
  (if was-ready
      (set-client-attempt-at! c ((client-now c)))
      (backoff! c)))

(define (backoff! c)
  (set-client-attempt-at! c (+ ((client-now c)) (client-delay c)))
  (set-client-delay! c (min backoff-max-ms (* 2 (client-delay c)))))

(define (try-connect! c)
  (let ((sock (socket AF_UNIX SOCK_STREAM 0)))
    (catch #t
      (lambda ()
        (connect sock AF_UNIX (client-path c))
        (fcntl sock F_SETFL (logior O_NONBLOCK (fcntl sock F_GETFL)))
        (set-client-sock! c sock)
        (set-client-state! c 'handshaking)
        (set-client-inbuf! c (make-bytevector 0))
        (set-client-deadline! c (+ ((client-now c)) hello-deadline-ms))
        (enqueue! c `(("type" . "hello") ("major" . ,major) ("client" . ,(client-label c))) #f))
      (lambda _
        (false-if-exception (close-port sock))
        (backoff! c)))))

(define (stale? c service generation)
  (let ((known (hash-ref (client-generations c) service #f)))
    (and (integer? generation) known (< generation known))))

(define (note-generation! c service generation)
  (when (and (string? service) (integer? generation))
    (let ((known (hash-ref (client-generations c) service #f)))
      (when (or (not known) (> generation known))
        (hash-set! (client-generations c) service generation)))))

(define (on-hello! c frame)
  (let ((instance (field frame "instance")) (previous (client-instance c)))
    (when (and previous (not (equal? previous instance)))
      (hash-clear! (client-generations c))
      (hash-clear! (client-latest c))
      (emit! c `(("type" . "instance-changed") ("instance" . ,instance))))
    (set-client-instance! c instance)
    (set-client-subscriber! c (field frame "subscriber"))
    (for-each (lambda (service)
                (note-generation! c (field service "name") (field service "generation")))
              (let ((services (field frame "services")))
                (if (vector? services) (vector->list services) '())))
    (set-client-state! c 'ready)
    (set-client-deadline! c #f)
    (set-client-delay! c backoff-min-ms)
    (emit! c `(("type" . "connected") ("instance" . ,instance)
               ("subscriber" . ,(client-subscriber c))
               ("services" . ,(or (field frame "services") #()))))
    (for-each (lambda (service)
                (enqueue! c `(("type" . "subscribe") ("service" . ,service)) #f))
              (reverse (client-wanted c)))
    (for-each (lambda (service)
                (enqueue! c `(("type" . "lease") ("service" . ,service)) #f))
              (reverse (client-leased c)))))

(define (handle-frame! c frame)
  (let ((type (field frame "type")) (service (field frame "service"))
        (generation (field frame "generation")))
    (cond
     ((not (string? type)) #t)
     ((equal? type "hello")
      (when (eq? 'handshaking (client-state c)) (on-hello! c frame)))
     ((not (eq? 'ready (client-state c)))
      (when (equal? type "error")
        (when (equal? (field frame "reason") "major")
          (set-client-state! c 'failed))
        (emit! c frame)))
     ;; A result is matched by its pending id, never by generation, so every
     ;; request completes exactly once.
     ((and service (not (equal? type "result")) (stale? c service generation)) #t)
     (else
      (note-generation! c service generation)
      (cond
       ((member type '("observation" "unavailable"))
        (hash-set! (client-latest c) service frame)
        (emit! c frame))
       ((equal? type "result")
        (let* ((id (field frame "request_id")) (pending (and (string? id) (hash-ref (client-pending c) id))))
          (when pending
            (hash-remove! (client-pending c) id)
            (emit! c frame))))
       ((equal? type "worker")
        (when (equal? (field frame "state") "stopped")
          (hash-remove! (client-latest c) service))
        (emit! c frame))
       ((equal? type "released")
        (set-client-leased! c (delete service (client-leased c)))
        (emit! c frame))
       ((equal? type "refused")
        (set-client-leased! c (delete service (client-leased c)))
        (emit! c frame))
       (else (emit! c frame)))))))

(define (split-lines! c)
  (let* ((buffer (client-inbuf c)) (length (bytevector-length buffer)))
    (let loop ((start 0) (i 0))
      (cond
       ((= i length)
        (let ((rest (make-bytevector (- length start))))
          (bytevector-copy! buffer start rest 0 (- length start))
          (set-client-inbuf! c rest)
          (> (bytevector-length rest) max-frame)))
       ((= (bytevector-u8-ref buffer i) 10)
        (let ((line (make-bytevector (- i start))))
          (bytevector-copy! buffer start line 0 (- i start))
          (let ((frame (catch #t
                         (lambda ()
                           (let ((value (json-string->scm (utf8->string line))))
                             (and (pair? value) value)))
                         (lambda _ 'bad))))
            (if (eq? frame 'bad)
                (begin (set-client-inbuf! c (make-bytevector 0)) 'bad)
                (begin (when frame (handle-frame! c frame))
                       (if (eq? 'disconnected (client-state c))
                           #f
                           (loop (+ i 1) (+ i 1))))))))
       (else (loop start (+ i 1)))))))

(define (read-available! c)
  (let ((chunk (make-bytevector 65536)))
    (let loop ()
      (let ((count (catch 'system-error
                     (lambda () (recv! (client-sock c) chunk))
                     (lambda (key . args) (if (would-block? key args) 'blocked 'dead)))))
        (cond
         ((eq? count 'blocked) #t)
         ((or (eq? count 'dead) (eqv? count 0))
          (disconnect! c "Hub connection closed"))
         (else
          (let* ((old (client-inbuf c)) (joined (make-bytevector (+ (bytevector-length old) count))))
            (bytevector-copy! old 0 joined 0 (bytevector-length old))
            (bytevector-copy! chunk 0 joined (bytevector-length old) count)
            (set-client-inbuf! c joined))
          (let ((verdict (split-lines! c)))
            (cond
             ((eq? verdict 'bad) (disconnect! c "Malformed hub frame"))
             ((and verdict (client-sock c)) (disconnect! c "Oversize hub frame"))
             ((client-sock c) (loop))))))))))

;; Drops earlier observation and unavailable frames of a service within one
;; batch: they share one slot, so only the newest is current.
(define (coalesce events)
  (let loop ((rest (reverse events)) (seen '()) (kept '()))
    (match rest
      (() kept)
      ((event . more)
       (let ((slot (and (member (field event "type") '("observation" "unavailable"))
                        (field event "service"))))
         (if (and slot (member slot seen))
             (loop more seen kept)
             (loop more (if slot (cons slot seen) seen) (cons event kept))))))))

(define (drain-events! c)
  (let ((events (reverse (client-events c))))
    (set-client-events! c '())
    (coalesce events)))

;; Advances the connection without blocking and returns the events received
;; since the last call, oldest first. Call after select reports the read or
;; write port ready, or when hub-client-timeout elapses.
(define (hub-client-poll! c)
  (let ((now ((client-now c))))
    (case (client-state c)
      ((disconnected)
       (when (>= now (client-attempt-at c)) (try-connect! c)))
      ((handshaking ready)
       (when (and (client-deadline c) (>= now (client-deadline c)))
         (disconnect! c "Hub handshake timed out"))))
    (when (client-sock c)
      (when (eq? 'dead (flush! c))
        (disconnect! c "Hub connection closed"))
      (when (client-sock c)
        (let ((ready (car (select (list (client-sock c)) '() '() 0))))
          (when (pair? ready) (read-available! c))))
      (when (client-sock c)
        (when (eq? 'dead (flush! c))
          (disconnect! c "Hub connection closed"))))
    (drain-events! c)))

(define (hub-client-read-port c) (client-sock c))
(define (hub-client-write-port c)
  (and (client-sock c) (pair? (client-out c)) (client-sock c)))

;; Milliseconds until poll must run again with no socket activity, or #f.
(define (hub-client-timeout c)
  (let ((now ((client-now c))))
    (cond
     ((pair? (client-events c)) 0)
     ((eq? 'failed (client-state c)) #f)
     ((eq? 'disconnected (client-state c)) (max 0 (- (client-attempt-at c) now)))
     ((client-deadline c) (max 0 (- (client-deadline c) now)))
     (else #f))))

(define (hub-client-close! c)
  (when (client-sock c)
    (false-if-exception (close-port (client-sock c)))
    (set-client-sock! c #f))
  (set-client-state! c 'failed))

;; Subscriptions persist across reconnects. While the hub is away the service
;; reads unavailable.
(define (hub-client-subscribe! c service)
  (unless (member service (client-wanted c))
    (set-client-wanted! c (cons service (client-wanted c))))
  (if (hub-client-connected? c)
      (enqueue! c `(("type" . "subscribe") ("service" . ,service)) #f)
      (emit! c (unavailable-event service "Hub unavailable")))
  (when (hub-client-connected? c) (flush! c))
  #t)

;; The hub drops results owed for an unsubscribed service, so each outstanding
;; action on it completes here as unknown.
(define (hub-client-unsubscribe! c service)
  (set-client-wanted! c (delete service (client-wanted c)))
  (hash-remove! (client-latest c) service)
  (for-each (lambda (id)
              (hash-remove! (client-pending c) id)
              (emit! c (result-event service id "unknown" "Unsubscribed; outcome unknown")))
            (sort (hash-fold (lambda (id pending ids)
                               (if (equal? service (car pending)) (cons id ids) ids))
                             '() (client-pending c))
                  string<?))
  (when (hub-client-connected? c)
    (enqueue! c `(("type" . "unsubscribe") ("service" . ,service)) #f)
    (flush! c))
  #t)

(define (valid-body? body)
  (and (pair? body)
       (<= (bytevector-length (string->utf8 (scm->json-string body))) max-body)))

(define (next-id! c)
  (set-client-counter! c (+ 1 (client-counter c)))
  (string-append "c" (number->string (client-counter c))))

;; Sends an action and returns its request id. The matching result arrives
;; from hub-client-poll! as a result event. A request that cannot reach the
;; hub completes at once as rejected; one that may have reached it and lost
;; its connection completes as unknown. Nothing is retried.
(define* (hub-client-action! c service body #:key (request-id (next-id! c)))
  (let ((reject (lambda (text)
                  (emit! c (result-event service request-id "rejected" text))
                  request-id)))
    (cond
     ((not (and (string? request-id) (<= 1 (string-length request-id))
                (<= (bytevector-length (string->utf8 request-id)) max-id)
                (not (string-any char-set:iso-control request-id))))
      (reject "Invalid request id"))
     ((hash-ref (client-pending c) request-id) (reject "Duplicate request id"))
     ((not (valid-body? body)) (reject "Invalid action body"))
     ((not (hub-client-connected? c)) (reject "Hub unavailable"))
     ((not (member service (client-wanted c))) (reject "Not subscribed"))
     ((queue-full? c) (reject "Hub is not reading; queue full"))
     (else
      (hash-set! (client-pending c) request-id (cons service #f))
      (enqueue! c `(("type" . "action") ("service" . ,service)
                    ("request_id" . ,request-id) ("body" . ,body))
                request-id)
      (when (eq? 'dead (flush! c))
        (disconnect! c "Hub connection closed"))
      request-id))))

(define (hub-client-lease! c service)
  (unless (member service (client-leased c))
    (set-client-leased! c (cons service (client-leased c))))
  (if (hub-client-connected? c)
      (begin (enqueue! c `(("type" . "lease") ("service" . ,service)) #f)
             (flush! c))
      (emit! c (unavailable-event service "Hub unavailable")))
  #t)

(define (hub-client-release! c service)
  (set-client-leased! c (delete service (client-leased c)))
  (when (hub-client-connected? c)
    (enqueue! c `(("type" . "release") ("service" . ,service)) #f)
    (flush! c))
  #t)

;; Writes one body to a leased service. Returns #f without sending when the
;; hub is away, the lease is not held, the body is invalid or the output queue
;; is full.
(define (hub-client-line! c service body)
  (and (hub-client-connected? c) (member service (client-leased c))
       (valid-body? body) (not (queue-full? c))
       (begin (enqueue! c `(("type" . "line") ("service" . ,service) ("body" . ,body)) #f)
              (flush! c)
              #t)))
