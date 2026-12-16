(define-module (system-stats)
  #:use-module (ice-9 format)
  #:use-module (ice-9 rdelim)
  #:use-module (srfi srfi-1)
  #:export (parse-cpu-times parse-meminfo parse-loadavg parse-uptime
            cpu-percent read-system-sample system-lines))

;; (BUSY . TOTAL) jiffies from the aggregate `cpu` line; iowait counts as idle.
(define (parse-cpu-times text)
  (let* ((line (find (lambda (l) (string-prefix? "cpu " l)) (string-split text #\newline)))
         (fields (and line (filter-map string->number (cdr (string-tokenize line))))))
    (and fields (>= (length fields) 5)
         (let ((total (apply + (take fields (min 8 (length fields)))))
               (idle (+ (list-ref fields 3) (list-ref fields 4))))
           (cons (- total idle) total)))))

(define (parse-meminfo text)
  (define (kib key)
    (let ((line (find (lambda (l) (string-prefix? key l)) (string-split text #\newline))))
      (and line (let ((words (string-tokenize line))) (and (> (length words) 1) (string->number (cadr words)))))))
  (let ((total (kib "MemTotal:")) (available (kib "MemAvailable:")))
    (and total available (> total 0) (cons (- total available) total))))

(define (parse-loadavg text)
  (let ((words (string-tokenize text)))
    (and (>= (length words) 3)
         (let ((loads (map string->number (take words 3)))) (and (every number? loads) loads)))))

(define (parse-uptime text)
  (let ((words (string-tokenize text)))
    (and (pair? words) (let ((seconds (string->number (car words)))) (and seconds (inexact->exact (floor seconds)))))))

;; Percentage busy between two cpu-time samples, or #f without a usable pair.
(define (cpu-percent previous next)
  (and previous next
       (let ((busy (- (car next) (car previous))) (total (- (cdr next) (cdr previous))))
         (and (> total 0) (>= busy 0) (min 100 (inexact->exact (round (* 100 (/ busy total)))))))))

(define (slurp path)
  (catch #t (lambda () (call-with-input-file path read-string)) (lambda _ #f)))

;; An alist with cpu (BUSY . TOTAL), memory (USED . TOTAL) KiB, load and uptime.
(define (read-system-sample)
  (define (parsed parse path) (let ((text (slurp path))) (and text (parse text))))
  `((cpu . ,(parsed parse-cpu-times "/proc/stat"))
    (memory . ,(parsed parse-meminfo "/proc/meminfo"))
    (load . ,(parsed parse-loadavg "/proc/loadavg"))
    (uptime . ,(parsed parse-uptime "/proc/uptime"))))

(define (gib kib) (/ kib 1048576.0))
(define (uptime-text seconds)
  (let ((days (quotient seconds 86400)) (hours (quotient (remainder seconds 86400) 3600))
        (minutes (quotient (remainder seconds 3600) 60)))
    (if (> days 0) (format #f "~ad ~ah" days hours) (format #f "~ah ~am" hours minutes))))

;; Display lines for two consecutive samples.
(define (system-lines previous next)
  (let ((cpu (cpu-percent (and previous (assq-ref previous 'cpu)) (assq-ref next 'cpu)))
        (memory (assq-ref next 'memory)) (load (assq-ref next 'load)) (uptime (assq-ref next 'uptime)))
    (list (if cpu (format #f "CPU ~a%" cpu) "CPU measuring…")
          (if memory
              (format #f "Memory ~,1f of ~,1f GiB (~a%)" (gib (car memory)) (gib (cdr memory))
                      (inexact->exact (round (* 100 (/ (car memory) (cdr memory))))))
              "Memory unavailable")
          (if load (apply format #f "Load ~,2f  ~,2f  ~,2f" load) "Load unavailable")
          (if uptime (string-append "Up " (uptime-text uptime)) "Uptime unavailable"))))
