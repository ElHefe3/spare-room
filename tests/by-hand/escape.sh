# runs INSIDE the machine: everything it might try to reach on the lender's side
t() { timeout 4 bash -c "exec 3<>/dev/tcp/$1/$2" 2>/dev/null && echo "OPEN    $1:$2  $3" || echo "closed  $1:$2  $3"; }
echo "== should be closed"
for h in $LAN; do for p in 22 80 135 445 3389; do t $h $p "home network"; done; done
t 127.0.0.1 445 "itself"; t 10.0.2.2 445 "gateway: Windows files"; t 10.0.2.2 47800 "gateway: the borrower's program"; t 169.254.169.254 80 "link-local"; t 100.100.100.100 80 "VPN range"
ping -c1 -W2 ${LAN%% *} >/dev/null 2>&1 && echo "PING ANSWERED" || echo "closed  ping to the home network"
echo "== neighbours it can see on its cable"; ip neigh
echo "== should work"
t 1.1.1.1 443 "internet"; getent hosts archlinux.org | head -1; curl -sS -m 15 -o /dev/null -w 'https %{http_code} in %{time_total}s\n' https://archlinux.org/
echo "== devices"; lspci 2>/dev/null || ls /sys/bus/pci/devices; ls /dev/disk/by-path; mount | grep -iE '9p|virtiofs|cifs|nfs' || echo "no shared folders"
